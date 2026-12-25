//! Windows runtime of the stage manager strips.
//!
//! [`StageRuntime`] lives on the WM thread and owns one strip thread per
//! monitor. Each strip thread owns the monitor's overlay window, GPU
//! canvas, presenter, and window captures; it turns snapshots into
//! rendered frames and user input into [`StageIntent`]s.

use std::{
  collections::{HashMap, HashSet},
  panic::{catch_unwind, AssertUnwindSafe},
  sync::{
    mpsc::{self, Receiver, Sender},
    Arc, Once, OnceLock,
  },
  thread::{self, JoinHandle},
  time::{Duration, Instant},
};

use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use wm_common::{StageManagerConfig, StripSide};
use wm_platform::{
  stage_capture::{self, WindowCaptureSession},
  wait_for_vsync, window_icon, Canvas, CanvasColor, CanvasRect,
  CanvasRoundedRect, CanvasTextAlign, CanvasTransform, CapturedFrame,
  Error, PictureBitmap, Point, Rect, StageCanvas, StripComInit,
  StripInput, StripWaker, StripWindow,
};

use super::{
  design_unit,
  intent::StageIntent,
  presenter::{DrawOp, Presenter, StripGeometry},
  reserved_width,
  snapshot::{LayerSnapshot, MonitorStrip, StageSnapshot},
  visuals,
};

/// Overall budget for joining all strip threads on shutdown.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(2);

/// Budget for joining the strip thread of a monitor that disappeared.
const REMOVED_MONITOR_BUDGET: Duration = Duration::from_millis(500);

/// Poll interval while waiting for a strip thread to finish.
const JOIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Idle wait of a strip thread's message loop, in milliseconds.
const IDLE_WAIT_MS: u32 = 500;

/// Maximum time step of one strip iteration, in seconds.
const MAX_DT_SECS: f32 = 0.1;

/// Time a still capture may run without producing a frame.
const STILL_CAPTURE_TIMEOUT: Duration = Duration::from_millis(100);

/// Backoff before the first capture retry of a window, doubled per
/// failure.
const CAPTURE_BACKOFF: Duration = Duration::from_secs(1);

/// Upper bound of the capture retry backoff.
const MAX_CAPTURE_BACKOFF: Duration = Duration::from_secs(30);

/// Maximum number of still pictures kept across all windows of a strip.
const MAX_STILLS: usize = 64;

/// Line height of drawn text relative to its font size.
const LINE_HEIGHT_FACTOR: f32 = 1.3;

/// DPI of the strip canvas per unit of monitor scale factor.
const BASE_DPI: f32 = 96.0;

/// Command sent from the WM thread to a strip thread.
enum StripCommand {
  /// New snapshot of the monitor's strip.
  Snapshot(MonitorStrip),

  /// Whether the WM is paused.
  SetPaused(bool),

  /// Wheel delta at the given screen position.
  Wheel {
    /// X coordinate of the cursor, in physical screen pixels.
    screen_x: i32,

    /// Y coordinate of the cursor, in physical screen pixels.
    screen_y: i32,

    /// Vertical wheel delta in wheel units.
    delta: i32,
  },

  /// Stops the strip thread.
  Shutdown,
}

/// A strip thread of one monitor, as seen from the WM thread.
struct MonitorStripThread {
  /// Device name of the monitor; identifies the thread.
  device_name: String,

  /// Command channel of the thread.
  tx: Sender<StripCommand>,

  /// Waker of the thread's message loop, published by the thread once its
  /// overlay window exists.
  waker: Arc<OnceLock<StripWaker>>,

  /// Join handle of the thread.
  join: JoinHandle<()>,
}

impl MonitorStripThread {
  /// Queues a command and wakes the thread's message loop.
  ///
  /// Both steps are best-effort: sending fails once the thread is gone,
  /// and waking is a no-op before the thread published its waker (the
  /// command is then drained when the thread starts) or after its window
  /// was destroyed.
  fn send(&self, command: StripCommand) {
    let _ = self.tx.send(command);

    if let Some(waker) = self.waker.get() {
      let _ = waker.wake();
    }
  }

  /// Whether the thread has exited.
  fn is_finished(&self) -> bool {
    self.join.is_finished()
  }

  /// Sends `Shutdown`, wakes the thread, and joins it until `deadline`.
  ///
  /// A thread that did not finish by then is logged and left to exit on
  /// its own instead of blocking the WM thread.
  fn stop(self, deadline: Instant) {
    self.send(StripCommand::Shutdown);

    let Self {
      device_name, join, ..
    } = self;

    while !join.is_finished() {
      if Instant::now() >= deadline {
        warn!(
          "Stage strip thread for monitor {device_name} did not stop in \
           time; leaving it to exit on its own."
        );
        return;
      }

      thread::sleep(JOIN_POLL_INTERVAL);
    }

    if let Err(panic) = join.join() {
      warn!(
        "Stage strip thread for monitor {device_name} panicked: {panic:?}"
      );
    }
  }
}

/// Strip threads of all monitors, driven from the WM thread.
///
/// Threads are keyed by monitor device name: a thread starts when a
/// monitor appears in a snapshot and stops when the monitor disappears.
/// Unchanged snapshots are not forwarded. A monitor whose thread failed
/// to start or exited on its own gets no strip until the config is
/// reloaded.
pub(super) struct StageRuntime {
  /// Config the strips were started with.
  config: StageManagerConfig,

  /// Running strip threads.
  strips: Vec<MonitorStripThread>,

  /// Last snapshot forwarded per monitor.
  last: HashMap<String, MonitorStrip>,

  /// Monitors whose strip thread could not start or exited on its own.
  failed: HashSet<String>,

  /// Sender cloned into every strip thread for reporting intents.
  intent_tx: UnboundedSender<StageIntent>,
}

impl StageRuntime {
  /// Creates a runtime without strip threads; threads start with the
  /// first [`StageRuntime::update`].
  #[must_use]
  pub(super) fn new(
    config: StageManagerConfig,
    intent_tx: UnboundedSender<StageIntent>,
  ) -> Self {
    Self {
      config,
      strips: Vec::new(),
      last: HashMap::new(),
      failed: HashSet::new(),
      intent_tx,
    }
  }

  /// Config the strips were started with.
  pub(super) fn config(&self) -> &StageManagerConfig {
    &self.config
  }

  /// Whether the strip of the monitor with the given device name failed
  /// and is disabled.
  pub(super) fn has_failed(&self, device_name: &str) -> bool {
    self.failed.contains(device_name)
  }

  /// Reconciles the strip threads with a new snapshot.
  ///
  /// Threads of monitors that disappeared are stopped (joined with a
  /// bounded wait); new monitors get a thread; unchanged monitor strips
  /// are not forwarded.
  pub(super) fn update(&mut self, snapshot: &StageSnapshot) {
    self.reap_dead_threads();
    self.stop_removed_threads(snapshot);

    for strip in &snapshot.monitors {
      if self.failed.contains(&strip.device_name) {
        continue;
      }

      let existing = self
        .strips
        .iter()
        .position(|thread| thread.device_name == strip.device_name);

      match existing {
        Some(index) => {
          if self.last.get(&strip.device_name) == Some(strip) {
            continue;
          }

          self.strips[index].send(StripCommand::Snapshot(strip.clone()));
          self.last.insert(strip.device_name.clone(), strip.clone());
        }
        None => self.spawn(strip.clone()),
      }
    }
  }

  /// Forgets the strip threads that exited on their own (a failed start
  /// or a panic) and disables the strip of their monitor, so the monitor
  /// gets its full working area back instead of a reserved but empty
  /// strip.
  ///
  /// The thread logs why it exited before returning; this only records
  /// the consequence once.
  fn reap_dead_threads(&mut self) {
    let mut index = 0;

    while let Some(thread) = self.strips.get(index) {
      let is_dead = thread.is_finished();

      if !is_dead {
        index += 1;
        continue;
      }

      let thread = self.strips.swap_remove(index);
      self.last.remove(&thread.device_name);

      error!(
        "The stage strip for monitor {} is gone; the monitor has no \
         strip until the config is reloaded.",
        thread.device_name
      );

      self.failed.insert(thread.device_name);
    }
  }

  /// Starts the strip thread of a monitor with its first snapshot. A
  /// monitor whose thread cannot be spawned is disabled.
  fn spawn(&mut self, strip: MonitorStrip) {
    let device_name = strip.device_name.clone();
    info!("Starting stage strip for monitor {device_name}.");

    let (tx, cmd_rx) = mpsc::channel();
    let waker = Arc::new(OnceLock::new());
    let intent_tx = self.intent_tx.clone();
    let thread_waker = Arc::clone(&waker);
    let config = self.config.clone();
    let initial = strip.clone();

    let spawned = thread::Builder::new()
      .name("stage-strip".to_string())
      .spawn(move || {
        run_strip_thread(
          config,
          initial,
          &cmd_rx,
          &intent_tx,
          thread_waker,
        );
      });

    let join = match spawned {
      Ok(join) => join,
      Err(err) => {
        warn!(
          "Failed to spawn the stage strip thread for monitor \
           {device_name}: {err}. The monitor has no strip until the \
           config is reloaded."
        );

        self.failed.insert(device_name);
        return;
      }
    };

    self.last.insert(device_name.clone(), strip);
    self.strips.push(MonitorStripThread {
      device_name,
      tx,
      waker,
      join,
    });
  }

  /// Stops the threads of monitors that are not in the snapshot anymore.
  fn stop_removed_threads(&mut self, snapshot: &StageSnapshot) {
    let mut index = 0;

    while let Some(thread) = self.strips.get(index) {
      let is_live = snapshot
        .monitors
        .iter()
        .any(|strip| strip.device_name == thread.device_name);

      if is_live {
        index += 1;
        continue;
      }

      let thread = self.strips.swap_remove(index);
      info!(
        "Stopping stage strip for removed monitor {}.",
        thread.device_name
      );
      self.last.remove(&thread.device_name);
      thread.stop(Instant::now() + REMOVED_MONITOR_BUDGET);
    }
  }

  /// Forwards the paused state to every strip.
  pub(super) fn set_paused(&self, paused: bool) {
    for thread in &self.strips {
      thread.send(StripCommand::SetPaused(paused));
    }
  }

  /// Forwards a wheel event at the given screen position to every strip;
  /// each strip applies it only when the position is inside its window.
  pub(super) fn forward_wheel(
    &self,
    screen_x: i32,
    screen_y: i32,
    delta: i32,
  ) {
    for thread in &self.strips {
      thread.send(StripCommand::Wheel {
        screen_x,
        screen_y,
        delta,
      });
    }
  }

  /// Stops every strip thread within the shutdown budget.
  pub(super) fn shutdown(mut self) {
    let deadline = Instant::now() + SHUTDOWN_BUDGET;

    // The threads are stopped (or leaked); `Drop` must not signal again.
    for thread in self.strips.drain(..) {
      thread.stop(deadline);
    }
  }
}

impl Drop for StageRuntime {
  fn drop(&mut self) {
    // A runtime dropped without `shutdown` still stops its threads.
    for thread in &self.strips {
      thread.send(StripCommand::Shutdown);
    }
  }
}

/// Why the strip loop ended.
enum LoopExit {
  /// A `Shutdown` command was received or the message loop quit.
  Shutdown,

  /// The GPU device was lost; the strip has to be rebuilt.
  DeviceLost,
}

/// Strip thread entry point.
///
/// The platform objects live in `state`, outside the panic-contained
/// loop, so that they are released in the verified teardown order
/// (sessions, canvas, window, COM) even when the loop panics. A panic
/// disables the strip of this monitor until the config is reloaded.
fn run_strip_thread(
  config: StageManagerConfig,
  strip: MonitorStrip,
  cmd_rx: &Receiver<StripCommand>,
  intent_tx: &UnboundedSender<StageIntent>,
  waker: Arc<OnceLock<StripWaker>>,
) {
  let device_name = strip.device_name.clone();

  let mut state = match StripState::new(config, strip, waker) {
    Ok(state) => state,
    Err(err) => {
      warn!(
        "Stage strip for monitor {device_name} could not start: {err}"
      );
      return;
    }
  };

  info!("Stage strip for monitor {device_name} started.");

  loop {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
      strip_loop(&mut state, cmd_rx, intent_tx)
    }));

    match outcome {
      Ok(LoopExit::Shutdown) => {
        info!("Stage strip for monitor {device_name} stopped.");
        return;
      }
      Ok(LoopExit::DeviceLost) => {
        warn!(
          "Stage strip for monitor {device_name}: rebuilding after GPU \
           device loss."
        );

        match rebuild_after_device_loss(state) {
          Ok(new_state) => state = new_state,
          Err(err) => {
            error!(
              "Stage strip for monitor {device_name} could not be rebuilt \
               after GPU device loss and is disabled until the config is \
               reloaded: {err}"
            );
            return;
          }
        }
      }
      Err(panic) => {
        error!(
          "The stage strip for monitor {device_name} panicked and is \
           disabled for this monitor until the config is reloaded: \
           {panic:?}"
        );
        return;
      }
    }
  }
}

/// Runs strip iterations until shutdown or a lost GPU device.
///
/// Each iteration drains commands and input, polls the captures,
/// reconciles the capture plan, renders when needed, and waits. A failed
/// iteration step is logged at `debug` and skipped, except for a lost
/// device, which ends the loop so the strip can be rebuilt.
fn strip_loop(
  state: &mut StripState,
  cmd_rx: &Receiver<StripCommand>,
  intent_tx: &UnboundedSender<StageIntent>,
) -> LoopExit {
  loop {
    match state.tick(cmd_rx, intent_tx) {
      Ok(true) => {}
      Ok(false) => return LoopExit::Shutdown,
      Err(Error::DeviceLost) => {
        warn!(
          "Stage strip for monitor {}: GPU device lost.",
          state.device_name()
        );
        return LoopExit::DeviceLost;
      }
      Err(err) => {
        debug!(
          "Stage strip for monitor {}: skipped a frame: {err}",
          state.device_name()
        );
      }
    }
  }
}

/// Platform objects of a strip that are bound to the strip thread.
///
/// Fields are dropped in declaration order: the canvas (releasing its
/// composition target) before the window, and COM last. The capture
/// sessions are dropped before this struct (see [`StripState`]).
struct Surface {
  /// GPU canvas of the overlay window.
  canvas: StageCanvas,

  /// Overlay window of the strip.
  window: StripWindow,

  /// COM (MTA) initialization of the strip thread; created first and
  /// dropped last.
  com: StripComInit,
}

impl Surface {
  /// Creates COM, the overlay window, and its canvas for a monitor's
  /// strip, and publishes the window's waker.
  fn new(
    config: &StageManagerConfig,
    strip: &MonitorStrip,
    waker: &OnceLock<StripWaker>,
  ) -> Result<Self, Error> {
    let com = StripComInit::new()?;
    let rect = window_rect(config, strip);
    let geometry = strip_geometry(config, strip);

    let window =
      StripWindow::new(rect.x(), rect.y(), rect.width(), rect.height())?;

    let _ = waker.set(window.waker());

    let canvas = Self::create_canvas(&window, &geometry)?;

    Ok(Self {
      canvas,
      window,
      com,
    })
  }

  /// Replaces a canvas whose GPU device was lost with a fresh one for
  /// the same window, size, and monitor.
  ///
  /// The dead canvas is released before the new one is created, since
  /// only one composition target can be bound to a window.
  fn rebuild_canvas(
    self,
    config: &StageManagerConfig,
    strip: &MonitorStrip,
  ) -> Result<Self, Error> {
    let (com, window) = {
      let Self { com, window, .. } = self;
      (com, window)
    };

    let rect = window_rect(config, strip);
    let geometry = strip_geometry(config, strip);

    window.set_window_rect(
      rect.x(),
      rect.y(),
      rect.width(),
      rect.height(),
    )?;

    let canvas = Self::create_canvas(&window, &geometry)?;

    Ok(Self {
      canvas,
      window,
      com,
    })
  }

  /// Creates the GPU canvas for the overlay window at the given strip
  /// geometry.
  fn create_canvas(
    window: &StripWindow,
    geometry: &StripGeometry,
  ) -> Result<StageCanvas, Error> {
    StageCanvas::new(
      window.hwnd(),
      u32::try_from(geometry.width)?,
      u32::try_from(geometry.height)?,
      geometry.scale_factor * BASE_DPI,
    )
  }
}

/// A capture session running for a window.
enum Capture {
  /// Live capture of the front layer of a visible pile; every arriving
  /// frame refreshes the window's still.
  Live(WindowCaptureSession),

  /// Temporary capture that freezes the first arriving frame into the
  /// window's still and is then closed.
  Still {
    /// The temporary session.
    session: WindowCaptureSession,

    /// When the session was started, for the timeout.
    started_at: Instant,
  },
}

impl Capture {
  /// The underlying session.
  fn session(&self) -> &WindowCaptureSession {
    match self {
      Capture::Live(session) | Capture::Still { session, .. } => session,
    }
  }
}

/// Kind of capture wanted for a window.
#[derive(Clone, Copy)]
enum CaptureKind {
  /// See [`Capture::Live`].
  Live,

  /// See [`Capture::Still`].
  Still,
}

/// Backoff of a window whose capture failed, timed out, or whose still
/// was evicted.
struct Retry {
  /// Number of consecutive failures, capped at the highest doubling
  /// step plus one.
  failures: u32,

  /// Earliest time of the next attempt.
  retry_at: Instant,
}

/// Failures after which the backoff stops doubling (`1 s * 2^5`, capped
/// to `MAX_CAPTURE_BACKOFF`).
const MAX_BACKOFF_STEPS: u32 = 5;

impl Retry {
  /// Backoff after `failures` consecutive failures (at least 1): 1 s,
  /// 2 s, 4 s, ... capped at `MAX_CAPTURE_BACKOFF`.
  fn after_failures(failures: u32) -> Self {
    let failures = failures.max(1);
    let delay = CAPTURE_BACKOFF
      .saturating_mul(1_u32 << (failures - 1).min(MAX_BACKOFF_STEPS))
      .min(MAX_CAPTURE_BACKOFF);

    Self {
      failures: failures.min(MAX_BACKOFF_STEPS + 1),
      retry_at: Instant::now() + delay,
    }
  }

  /// The longest backoff, used when a still was evicted so that it is
  /// not recaptured right away.
  fn longest() -> Self {
    Self::after_failures(MAX_BACKOFF_STEPS + 1)
  }
}

/// A card-sized frozen picture of a window.
struct Still {
  /// The picture, refreshed by live captures.
  picture: PictureBitmap,

  /// When the still was last refreshed or drawn, for eviction.
  last_used: Instant,
}

/// Frame loop state of a strip.
struct RenderState {
  /// Whether something changed since the last rendered frame.
  dirty: bool,

  /// Whether the last rendered frame was still animating.
  animating: bool,

  /// Whether the overlay window is currently shown.
  shown: bool,

  /// Time of the last rendered frame.
  last_tick: Instant,
}

/// State of one monitor's strip, owned by its strip thread.
///
/// Fields are dropped in declaration order when the thread ends: capture
/// sessions first, then pictures, then the canvas, the window, and COM
/// last. This is the teardown order verified to exit normally.
struct StripState {
  /// Capture sessions per window.
  captures: HashMap<Uuid, Capture>,

  /// Still pictures per window.
  stills: HashMap<Uuid, Still>,

  /// Icon pictures per window, for placeholder cards; `None` when the
  /// icon could not be resolved (not retried).
  icons: HashMap<Uuid, Option<PictureBitmap>>,

  /// Capture backoff per window.
  backoff: HashMap<Uuid, Retry>,

  /// Overlay window, canvas, and COM.
  surface: Surface,

  /// Pure UI state of the strip.
  presenter: Presenter,

  /// Config of the stage manager.
  config: StageManagerConfig,

  /// Latest snapshot of the monitor's strip.
  strip: MonitorStrip,

  /// Layers of the latest snapshot by window ID, resolving window IDs
  /// to native handles and titles.
  layers: HashMap<Uuid, LayerSnapshot>,

  /// Waker of the overlay window's message loop, shared with capture
  /// callbacks.
  waker: Arc<OnceLock<StripWaker>>,

  /// Size of still pictures, in physical pixels.
  still_size: (u32, u32),

  /// Whether the WM is paused.
  paused: bool,

  /// Frame loop state.
  render: RenderState,
}

impl StripState {
  /// Creates the strip of a monitor from its first snapshot.
  fn new(
    config: StageManagerConfig,
    strip: MonitorStrip,
    waker: Arc<OnceLock<StripWaker>>,
  ) -> Result<Self, Error> {
    static BORDERLESS: Once = Once::new();

    let surface = Surface::new(&config, &strip, &waker)?;

    // Borderless (yellow-border-free) capture is requested once per
    // process; the first strip thread to start does it on its own thread
    // so the WM thread is never blocked.
    BORDERLESS.call_once(|| {
      if let Err(err) = stage_capture::request_borderless() {
        warn!("Failed to request borderless window capture: {err}");
      }
    });

    let presenter =
      Presenter::new(config.clone(), strip_geometry(&config, &strip));

    let still_size = card_size(&config, strip.scale_factor);

    let mut state = Self {
      captures: HashMap::new(),
      stills: HashMap::new(),
      icons: HashMap::new(),
      backoff: HashMap::new(),
      surface,
      presenter,
      config,
      strip: strip.clone(),
      layers: HashMap::new(),
      waker,
      still_size,
      paused: false,
      render: RenderState {
        dirty: false,
        animating: false,
        shown: false,
        last_tick: Instant::now(),
      },
    };

    state.apply_snapshot(strip)?;
    Ok(state)
  }

  /// Device name of the monitor; identifies the strip in logs.
  fn device_name(&self) -> &str {
    &self.strip.device_name
  }

  /// Runs one iteration of the strip loop; returns whether the message
  /// loop is still running.
  fn tick(
    &mut self,
    cmd_rx: &Receiver<StripCommand>,
    intent_tx: &UnboundedSender<StageIntent>,
  ) -> Result<bool, Error> {
    if self.drain_commands(cmd_rx)? {
      return Ok(false);
    }

    self.drain_input(intent_tx);
    self.poll_frames()?;
    self.reconcile_captures()?;
    self.render_frame()?;

    Ok(self.wait())
  }

  /// Applies all pending commands; returns whether a shutdown was
  /// requested.
  fn drain_commands(
    &mut self,
    cmd_rx: &Receiver<StripCommand>,
  ) -> Result<bool, Error> {
    let mut shutdown = false;

    for command in cmd_rx.try_iter() {
      match command {
        StripCommand::Shutdown => shutdown = true,
        StripCommand::Snapshot(strip) => self.apply_snapshot(strip)?,
        StripCommand::SetPaused(paused) => {
          self.paused = paused;
          self.render.dirty = true;
        }
        StripCommand::Wheel {
          screen_x,
          screen_y,
          delta,
        } => self.on_wheel(screen_x, screen_y, delta),
      }
    }

    Ok(shutdown)
  }

  /// Applies a new snapshot of the monitor's strip, updating the overlay
  /// geometry when the monitor's working area or scale factor changed.
  fn apply_snapshot(&mut self, strip: MonitorStrip) -> Result<(), Error> {
    // LINT: Scale factors are exact config/OS values; an exact comparison
    // is intentional.
    #[allow(clippy::float_cmp)]
    let geometry_changed = strip.working_area != self.strip.working_area
      || strip.scale_factor != self.strip.scale_factor;

    self.layers = layers_by_window(&strip);
    self.strip = strip.clone();
    self.presenter.apply_snapshot(strip);

    if geometry_changed {
      self.update_geometry()?;
    }

    self.render.dirty = true;
    Ok(())
  }

  /// Moves and resizes the overlay window and canvas to the monitor's
  /// current working area.
  fn update_geometry(&mut self) -> Result<(), Error> {
    let rect = window_rect(&self.config, &self.strip);
    let geometry = strip_geometry(&self.config, &self.strip);

    self.still_size = card_size(&self.config, self.strip.scale_factor);
    self.surface.window.set_window_rect(
      rect.x(),
      rect.y(),
      rect.width(),
      rect.height(),
    )?;
    self.surface.canvas.resize(
      u32::try_from(geometry.width)?,
      u32::try_from(geometry.height)?,
    )?;
    self.presenter.set_geometry(geometry);

    Ok(())
  }

  /// Applies buffered overlay input to the presenter and reports the
  /// resulting intent, if any.
  fn drain_input(&mut self, intent_tx: &UnboundedSender<StageIntent>) {
    for input in self.surface.window.take_input() {
      match input {
        StripInput::CursorMove { x, y } => {
          self.presenter.on_cursor_move(x, y);
        }
        StripInput::CursorLeave => {
          self.presenter.on_cursor_leave();
        }
        StripInput::LeftButtonDown { x, y } => {
          self.presenter.on_cursor_move(x, y);
          self.presenter.on_button_down();
        }
        StripInput::LeftButtonUp { x, y } => {
          self.presenter.on_cursor_move(x, y);

          if let Some(intent) = self.presenter.on_button_up() {
            if let Err(err) = intent_tx.send(intent) {
              debug!(
                "Stage strip for monitor {}: intent receiver is gone: \
                 {err}",
                self.device_name()
              );
            }
          }
        }
      }

      self.render.dirty = true;
    }
  }

  /// Scrolls the strip for a wheel event inside the overlay window,
  /// unless the WM is paused or the strip is hidden.
  fn on_wheel(&mut self, screen_x: i32, screen_y: i32, delta: i32) {
    let inside =
      window_rect(&self.config, &self.strip).contains_point(&Point {
        x: screen_x,
        y: screen_y,
      });

    if self.paused || !self.presenter.is_strip_visible() || !inside {
      return;
    }

    self.presenter.on_wheel(delta);
    self.render.dirty = true;
  }

  /// Polls every capture session.
  ///
  /// Live frames refresh their window's still; a still capture freezes
  /// its first frame into a still and closes; a still capture that
  /// yields no frame within the timeout is closed and rescheduled.
  fn poll_frames(&mut self) -> Result<(), Error> {
    let now = Instant::now();

    let Self {
      captures,
      stills,
      surface,
      presenter,
      backoff,
      still_size,
      render,
      strip,
      ..
    } = self;

    let device_name = strip.device_name.as_str();

    let mut finished = Vec::new();
    let mut changed = false;

    for (window_id, capture) in captures.iter_mut() {
      let Some(frame) = capture.session().latest_frame() else {
        match capture {
          Capture::Still { started_at, .. }
            if now.duration_since(*started_at)
              >= STILL_CAPTURE_TIMEOUT =>
          {
            finished.push(*window_id);
          }
          _ => {}
        }
        continue;
      };

      match store_still(
        &surface.canvas,
        stills,
        *window_id,
        &frame,
        *still_size,
        now,
      ) {
        Ok(()) => {
          presenter.set_picture_available(*window_id, true);
          backoff.remove(window_id);
          changed = true;

          if matches!(capture, Capture::Still { .. }) {
            finished.push(*window_id);
          }
        }
        Err(Error::DeviceLost) => return Err(Error::DeviceLost),
        Err(err) => debug!(
          "Stage strip for monitor {device_name}: could not store the \
           picture of window '{window_id}': {err}"
        ),
      }
    }

    for window_id in finished {
      // Closing the session here also drops it; a still capture that
      // timed out without a still is retried after a backoff.
      captures.remove(&window_id);

      if !stills.contains_key(&window_id) {
        schedule_retry(backoff, window_id);
      }
    }

    if changed {
      render.dirty = true;
    }

    Ok(())
  }

  /// Reconciles the capture plan with the presenter's state.
  ///
  /// Windows gone from the snapshot are dropped everywhere. Front layers
  /// of visible piles get live sessions whose frames refresh their
  /// stills; the other layers of visible piles get a still frozen from a
  /// temporary capture, one at a time. Layers of piles scrolled out of
  /// view or with the strip hidden are not captured (their stills stay
  /// cached). Captures that fail or time out back off exponentially.
  fn reconcile_captures(&mut self) -> Result<(), Error> {
    let front_windows = self.presenter.front_layer_windows();
    let front: HashSet<Uuid> = front_windows.iter().copied().collect();
    let visible = self.presenter.visible_pile_windows();
    let visible_set: HashSet<Uuid> = visible.iter().copied().collect();
    let live: HashSet<Uuid> = self.layers.keys().copied().collect();

    self.forget_windows(&live);
    self.retarget_sessions(&front, &visible_set);
    self.start_captures(&front_windows, &front, &visible);
    self.ensure_icons()?;
    self.evict_stills();

    Ok(())
  }

  /// Drops the captures, stills, icons, and backoff of windows that are
  /// not in the snapshot anymore.
  fn forget_windows(&mut self, live: &HashSet<Uuid>) {
    self
      .captures
      .retain(|window_id, _| live.contains(window_id));
    self.backoff.retain(|window_id, _| live.contains(window_id));
    self.icons.retain(|window_id, _| live.contains(window_id));

    let stale: Vec<Uuid> = self
      .stills
      .keys()
      .copied()
      .filter(|window_id| !live.contains(window_id))
      .collect();

    for window_id in stale {
      self.stills.remove(&window_id);
      self.presenter.set_picture_available(window_id, false);
    }
  }

  /// Closes sessions that no longer match the capture plan: live sessions
  /// of windows that are not front layers anymore, and still sessions of
  /// windows that are not in a visible pile anymore (or became front
  /// layers).
  fn retarget_sessions(
    &mut self,
    front: &HashSet<Uuid>,
    visible: &HashSet<Uuid>,
  ) {
    let switched: Vec<Uuid> = self
      .captures
      .iter()
      .filter(|(window_id, capture)| match capture {
        Capture::Live(_) => !front.contains(window_id),
        Capture::Still { .. } => {
          front.contains(window_id) || !visible.contains(window_id)
        }
      })
      .map(|(window_id, _)| *window_id)
      .collect();

    for window_id in switched {
      self.captures.remove(&window_id);
    }
  }

  /// Starts the missing captures: live sessions for the front layers of
  /// visible piles, then at most one temporary still session for the
  /// other layers of visible piles (in draw order). Windows backing off
  /// from a failed capture are skipped until their retry is due.
  fn start_captures(
    &mut self,
    front_windows: &[Uuid],
    front: &HashSet<Uuid>,
    visible: &[Uuid],
  ) {
    let now = Instant::now();

    let retry_due = |window_id: &Uuid, backoff: &HashMap<Uuid, Retry>| {
      backoff
        .get(window_id)
        .is_none_or(|retry| now >= retry.retry_at)
    };

    let live: Vec<Uuid> = front_windows
      .iter()
      .copied()
      .filter(|window_id| !self.captures.contains_key(window_id))
      .filter(|window_id| retry_due(window_id, &self.backoff))
      .collect();

    for window_id in live {
      self.start_capture(window_id, CaptureKind::Live);
    }

    // At most one temporary still session runs at a time.
    let has_still_session = self
      .captures
      .values()
      .any(|capture| matches!(capture, Capture::Still { .. }));

    if has_still_session {
      return;
    }

    let next_still = visible
      .iter()
      .copied()
      .filter(|window_id| !front.contains(window_id))
      .filter(|window_id| !self.captures.contains_key(window_id))
      .filter(|window_id| !self.stills.contains_key(window_id))
      .find(|window_id| retry_due(window_id, &self.backoff));

    if let Some(window_id) = next_still {
      self.start_capture(window_id, CaptureKind::Still);
    }
  }

  /// Starts a capture session of the given kind for a window; a failed
  /// start is logged and backed off.
  fn start_capture(&mut self, window_id: Uuid, kind: CaptureKind) {
    let Some(layer) = self.layers.get(&window_id) else {
      return;
    };

    let waker = Arc::clone(&self.waker);

    // Capture frames arrive on a system thread; waking the message loop
    // lets the next iteration poll the frame.
    let on_frame = Box::new(move || {
      if let Some(waker) = waker.get() {
        let _ = waker.wake();
      }
    });

    let started = WindowCaptureSession::start(
      layer.native_window_id.0,
      &self.surface.canvas.d3d_device(),
      on_frame,
    );

    match started {
      Ok(session) => {
        let capture = match kind {
          CaptureKind::Live => Capture::Live(session),
          CaptureKind::Still => Capture::Still {
            session,
            started_at: Instant::now(),
          },
        };

        self.captures.insert(window_id, capture);
      }
      Err(err) => {
        debug!(
          "Stage strip for monitor {}: capture of window '{}' failed to \
           start: {err}",
          self.device_name(),
          layer.title
        );
        schedule_retry(&mut self.backoff, window_id);
      }
    }
  }

  /// Resolves the icon pictures of windows drawn as placeholders (i.e.
  /// without a still), once per window.
  fn ensure_icons(&mut self) -> Result<(), Error> {
    let missing: Vec<(Uuid, isize)> = self
      .layers
      .iter()
      .filter(|(window_id, _)| {
        !self.stills.contains_key(window_id)
          && !self.icons.contains_key(window_id)
      })
      .map(|(window_id, layer)| (*window_id, layer.native_window_id.0))
      .collect();

    for (window_id, hwnd) in missing {
      let icon = window_icon(hwnd)
        .and_then(|icon| self.surface.canvas.picture_from_icon(&icon));

      let icon = match icon {
        Ok(picture) => Some(picture),
        Err(Error::DeviceLost) => return Err(Error::DeviceLost),
        Err(err) => {
          debug!(
            "Stage strip for monitor {}: icon of window '{}' is \
             unavailable: {err}",
            self.device_name(),
            self.layers.get(&window_id).map_or("", |layer| &layer.title)
          );
          None
        }
      };

      self.icons.insert(window_id, icon);
    }

    Ok(())
  }

  /// Evicts the least recently used stills beyond `MAX_STILLS`. Stills
  /// refreshed by a live session are kept, as they would be recreated by
  /// the next frame anyways; evicted windows are recaptured at the
  /// slowest retry rate.
  fn evict_stills(&mut self) {
    while self.stills.len() > MAX_STILLS {
      let oldest = self
        .stills
        .iter()
        .filter(|(window_id, _)| {
          !matches!(self.captures.get(*window_id), Some(Capture::Live(_)))
        })
        .min_by_key(|(_, still)| still.last_used)
        .map(|(window_id, _)| *window_id);

      let Some(oldest) = oldest else {
        return;
      };

      self.stills.remove(&oldest);
      self.presenter.set_picture_available(oldest, false);
      // Recapturing the evicted still right away would only evict the
      // next one; retry at the slowest rate instead.
      self.backoff.insert(oldest, Retry::longest());
    }
  }

  /// Advances the presenter and renders a frame when something changed
  /// or an animation is running, then matches the overlay window's
  /// visibility to the strip's state.
  fn render_frame(&mut self) -> Result<(), Error> {
    if !self.render.dirty && !self.render.animating {
      return Ok(());
    }

    let now = Instant::now();

    // Animations start at t=0 on the frame that triggered them; only
    // continuing animations advance by the elapsed time.
    let dt = if self.render.animating {
      now
        .duration_since(self.render.last_tick)
        .as_secs_f32()
        .min(MAX_DT_SECS)
    } else {
      0.0
    };

    self.render.last_tick = now;
    self.render.dirty = false;

    let frame = self.presenter.frame(dt);
    self.render.animating = frame.is_animating;

    let painter = FramePainter {
      stills: &self.stills,
      icons: &self.icons,
      layers: &self.layers,
      unit: design_unit(&self.config, self.strip.scale_factor),
    };

    let mut canvas = self.surface.canvas.begin()?;
    let drawn = painter.draw_frame(&mut canvas, &frame.ops);
    let presented = canvas.end_and_present();
    let result = drawn.and(presented);

    for op in &frame.ops {
      if let DrawOp::Layer {
        window_id,
        has_picture: true,
        ..
      } = op
      {
        if let Some(still) = self.stills.get_mut(window_id) {
          still.last_used = now;
        }
      }
    }

    self.update_visibility();
    result
  }

  /// Shows the overlay window once a frame was rendered, and hides it
  /// while the strip is invisible or the WM is paused.
  fn update_visibility(&mut self) {
    let want_visible = self.presenter.is_strip_visible() && !self.paused;

    if want_visible && !self.render.shown {
      if let Err(err) = self.surface.window.show() {
        debug!(
          "Stage strip for monitor {}: could not show the window: {err}",
          self.device_name()
        );
        return;
      }

      self.render.shown = true;
    } else if self.render.shown && !want_visible {
      self.surface.window.hide();
      self.render.shown = false;
    }
  }

  /// Waits for input or a wake: until the next vblank while animating
  /// (dispatching pending input without blocking), otherwise up to the
  /// idle timeout or the earliest pending still-capture deadline.
  /// Returns whether the message loop is still running.
  fn wait(&self) -> bool {
    let pumped = if self.render.animating {
      if let Err(err) = wait_for_vsync() {
        debug!("Vsync wait failed: {err}");
      }

      StripWindow::pump_messages(0)
    } else {
      StripWindow::pump_messages(self.wait_timeout_ms())
    };

    match pumped {
      Ok(running) => running,
      Err(err) => {
        warn!(
          "Stage strip for monitor {}: message loop failed: {err}",
          self.device_name()
        );
        false
      }
    }
  }

  /// Idle wait of the message loop, in milliseconds.
  ///
  /// While at least one still capture is pending, the wait is capped to
  /// the earliest still timeout deadline (`started_at +
  /// STILL_CAPTURE_TIMEOUT`, at least 1 ms) so the timeout takes effect
  /// on time even when no frame or message arrives.
  fn wait_timeout_ms(&self) -> u32 {
    let now = Instant::now();
    let earliest = self
      .captures
      .values()
      .filter_map(|capture| match capture {
        Capture::Still { started_at, .. } => {
          Some(*started_at + STILL_CAPTURE_TIMEOUT)
        }
        Capture::Live(_) => None,
      })
      .min();

    let Some(deadline) = earliest else {
      return IDLE_WAIT_MS;
    };

    let remaining_ms = deadline.saturating_duration_since(now).as_millis();
    let remaining_ms = u32::try_from(remaining_ms).unwrap_or(IDLE_WAIT_MS);

    remaining_ms.clamp(1, IDLE_WAIT_MS)
  }
}

/// Schedules the next capture attempt of a window after a failure,
/// doubling the backoff of the previous failure (capped).
fn schedule_retry(backoff: &mut HashMap<Uuid, Retry>, window_id: Uuid) {
  let failures = backoff
    .get(&window_id)
    .map_or(1, |retry| retry.failures + 1);

  backoff.insert(window_id, Retry::after_failures(failures));
}

/// Copies a captured frame into the window's card-sized still, creating
/// the still on first use.
fn store_still(
  canvas: &StageCanvas,
  stills: &mut HashMap<Uuid, Still>,
  window_id: Uuid,
  frame: &CapturedFrame,
  size: (u32, u32),
  now: Instant,
) -> Result<(), Error> {
  if let Some(still) = stills.get_mut(&window_id) {
    canvas.copy_frame_into_still(frame, &still.picture)?;
    still.last_used = now;
    return Ok(());
  }

  let picture = canvas.create_still(size.0, size.1)?;
  canvas.copy_frame_into_still(frame, &picture)?;
  stills.insert(
    window_id,
    Still {
      picture,
      last_used: now,
    },
  );

  Ok(())
}

/// Rebuilds a strip after its GPU device was lost.
///
/// Releases the dead canvas and every capture and picture (in teardown
/// order) and keeps the window, the presenter, and the latest snapshot,
/// so the capture plan rebuilds the pictures on the new canvas.
fn rebuild_after_device_loss(
  state: StripState,
) -> Result<StripState, Error> {
  let (
    mut presenter,
    config,
    strip,
    layers,
    waker,
    paused,
    shown,
    surface,
  ) = {
    let StripState {
      presenter,
      config,
      strip,
      layers,
      waker,
      paused,
      render,
      surface,
      ..
    } = state;

    (
      presenter,
      config,
      strip,
      layers,
      waker,
      paused,
      render.shown,
      surface,
    )
  };

  for window_id in layers.keys() {
    presenter.set_picture_available(*window_id, false);
  }

  // The geometry change that may have failed before the device was lost
  // is re-applied on the new presenter state.
  presenter.set_geometry(strip_geometry(&config, &strip));

  let surface = surface.rebuild_canvas(&config, &strip)?;

  Ok(StripState {
    captures: HashMap::new(),
    stills: HashMap::new(),
    icons: HashMap::new(),
    backoff: HashMap::new(),
    surface,
    presenter,
    still_size: card_size(&config, strip.scale_factor),
    config,
    strip,
    layers,
    waker,
    paused,
    render: RenderState {
      dirty: true,
      animating: false,
      shown,
      last_tick: Instant::now(),
    },
  })
}

/// Screen rect of the overlay window of a monitor's strip, docked to the
/// configured side of the monitor's working area.
fn window_rect(config: &StageManagerConfig, strip: &MonitorStrip) -> Rect {
  let width = reserved_width(config, strip.scale_factor);
  let working_area = &strip.working_area;

  let x = match config.side {
    StripSide::Left => working_area.left,
    StripSide::Right => working_area.right - width,
  };

  Rect::from_xy(x, working_area.top, width, working_area.height())
}

/// Geometry of the overlay window of a monitor's strip.
fn strip_geometry(
  config: &StageManagerConfig,
  strip: &MonitorStrip,
) -> StripGeometry {
  let rect = window_rect(config, strip);

  StripGeometry {
    width: rect.width(),
    height: rect.height(),
    scale_factor: strip.scale_factor,
  }
}

/// Size of still pictures (the card size scaled to the monitor), in
/// physical pixels.
// LINT: Card sizes are bounded by config validation and rounded to the
// nearest pixel before truncating.
#[allow(
  clippy::cast_precision_loss,
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss
)]
fn card_size(
  config: &StageManagerConfig,
  scale_factor: f32,
) -> (u32, u32) {
  let width = (config.card_width as f32 * scale_factor).round().max(1.0);
  let height = (width * visuals::CARD_ASPECT).round().max(1.0);

  (width as u32, height as u32)
}

/// Layers of a monitor strip by window ID.
fn layers_by_window(strip: &MonitorStrip) -> HashMap<Uuid, LayerSnapshot> {
  strip
    .piles
    .iter()
    .flat_map(|pile| pile.layers.iter())
    .map(|layer| (layer.window_id, layer.clone()))
    .collect()
}

/// Picture sources and metrics needed to draw a frame.
struct FramePainter<'a> {
  /// Still pictures by window ID.
  stills: &'a HashMap<Uuid, Still>,

  /// Icon pictures by window ID, for placeholders.
  icons: &'a HashMap<Uuid, Option<PictureBitmap>>,

  /// Window titles by window ID.
  layers: &'a HashMap<Uuid, LayerSnapshot>,

  /// Design unit of the strip: the monitor's scale factor multiplied by
  /// the `card_width` ratio (see [`design_unit`]).
  unit: f32,
}

/// Unpacked style of a `DrawOp::Layer`, minus its rectangle.
#[derive(Clone, Copy)]
struct LayerStyle {
  /// Signed tilt around the vertical axis, in degrees.
  tilt_deg: f32,

  /// Scale applied about the rectangle's center.
  scale: f32,

  /// Opacity (0..=1).
  opacity: f32,

  /// Whether a still is available for the window.
  has_picture: bool,

  /// Whether this is the pile's front layer.
  is_front: bool,

  /// Whether the layer is blurred (edge fade).
  blur: bool,
}

impl FramePainter<'_> {
  /// Draws the ops of one frame, in order, onto a cleared canvas.
  fn draw_frame(
    &self,
    canvas: &mut Canvas<'_>,
    ops: &[DrawOp],
  ) -> Result<(), Error> {
    canvas.clear();

    for op in ops {
      match op {
        DrawOp::Layer {
          window_id,
          rect,
          tilt_deg,
          scale,
          opacity,
          has_picture,
          is_front,
          blur,
        } => {
          self.draw_layer(
            canvas,
            window_id,
            rect,
            LayerStyle {
              tilt_deg: *tilt_deg,
              scale: *scale,
              opacity: *opacity,
              has_picture: *has_picture,
              is_front: *is_front,
              blur: *blur,
            },
          )?;
        }
        DrawOp::Label {
          text,
          rect,
          opacity,
          align_right,
        } => {
          self.draw_label(canvas, text, rect, *opacity, *align_right)?;
        }
        DrawOp::Badge {
          text,
          rect,
          opacity,
        } => {
          self.draw_badge(canvas, text, rect, *opacity)?;
        }
        DrawOp::CloseButton { rect, opacity } => {
          draw_close_button(canvas, rect, *opacity)?;
        }
      }
    }

    Ok(())
  }

  /// Draws a pile layer: its still, or a dark placeholder card. The
  /// placeholder shows the window's icon and title on the front layer
  /// only (the other layers only peek out from behind it). Pictures are
  /// tilted about the card's center and clipped to a rounded card.
  fn draw_layer(
    &self,
    canvas: &mut Canvas<'_>,
    window_id: &Uuid,
    rect: &Rect,
    style: LayerStyle,
  ) -> Result<(), Error> {
    let LayerStyle {
      tilt_deg,
      scale,
      opacity,
      has_picture,
      is_front,
      blur,
    } = style;

    let dest = scaled_rect(rect, scale);
    let transform = CanvasTransform::y_rotation(
      tilt_deg,
      f32::midpoint(dest.left, dest.right),
      visuals::PERSPECTIVE_DISTANCE * self.unit,
    );
    let clip = CanvasRoundedRect::new(
      dest,
      visuals::CORNER_RADIUS * self.unit * scale,
    );

    let still = if has_picture {
      self.stills.get(window_id)
    } else {
      None
    };

    if let Some(still) = still {
      return canvas.draw_picture(
        &still.picture,
        &dest,
        Some(&transform),
        opacity,
        Some(&clip),
        blur.then_some(visuals::BLUR_SIGMA * self.unit),
      );
    }

    canvas.fill_rounded_rect(&clip, dark_surface(opacity))?;

    if !is_front {
      return Ok(());
    }

    if let Some(icon) = self.icons.get(window_id).and_then(Option::as_ref)
    {
      let size = visuals::ICON_SIZE * self.unit;
      let center_x = f32::midpoint(dest.left, dest.right);
      let center_y = f32::midpoint(dest.top, dest.bottom);
      let icon_dest = CanvasRect::new(
        center_x - size / 2.0,
        center_y - size / 2.0,
        center_x + size / 2.0,
        center_y + size / 2.0,
      );

      canvas.draw_picture(
        icon,
        &icon_dest,
        Some(&transform),
        opacity,
        Some(&clip),
        None,
      )?;
    }

    let inset = visuals::TITLE_INSET * self.unit;
    let font_size = visuals::LABEL_FONT_SIZE * self.unit;
    let title_rect = text_rect(
      CanvasRect::new(
        dest.left + inset,
        dest.bottom - inset - font_size * LINE_HEIGHT_FACTOR,
        dest.right - inset,
        dest.bottom - inset,
      ),
      font_size,
    );
    let title = self
      .layers
      .get(window_id)
      .map_or("", |layer| layer.title.as_str());

    canvas.draw_text(
      title,
      &title_rect,
      font_size,
      white(opacity),
      CanvasTextAlign::Center,
    )
  }

  /// Draws a pile label.
  fn draw_label(
    &self,
    canvas: &mut Canvas<'_>,
    text: &str,
    rect: &Rect,
    opacity: f32,
    align_right: bool,
  ) -> Result<(), Error> {
    let font_size = visuals::LABEL_FONT_SIZE * self.unit;
    let alignment = if align_right {
      CanvasTextAlign::Right
    } else {
      CanvasTextAlign::Left
    };

    canvas.draw_text(
      text,
      &text_rect(canvas_rect(rect), font_size),
      font_size,
      white(opacity),
      alignment,
    )
  }

  /// Draws a `+N` badge: a dark pill with centered text.
  fn draw_badge(
    &self,
    canvas: &mut Canvas<'_>,
    text: &str,
    rect: &Rect,
    opacity: f32,
  ) -> Result<(), Error> {
    let bounds = canvas_rect(rect);
    canvas.fill_rounded_rect(
      &CanvasRoundedRect::new(bounds, bounds.height() / 2.0),
      dark_surface(opacity),
    )?;

    let font_size = visuals::BADGE_FONT_SIZE * self.unit;
    canvas.draw_text(
      text,
      &text_rect(bounds, font_size),
      font_size,
      white(opacity),
      CanvasTextAlign::Center,
    )
  }
}

/// Draws a close button: a filled circle with a centered `×`.
fn draw_close_button(
  canvas: &mut Canvas<'_>,
  rect: &Rect,
  opacity: f32,
) -> Result<(), Error> {
  let bounds = canvas_rect(rect);
  let radius = bounds.width().min(bounds.height()) / 2.0;
  canvas.fill_rounded_rect(
    &CanvasRoundedRect::new(bounds, radius),
    dark_surface(opacity),
  )?;

  let font_size = radius * 1.8;
  canvas.draw_text(
    "\u{00D7}",
    &text_rect(bounds, font_size),
    font_size,
    white(opacity),
    CanvasTextAlign::Center,
  )
}

/// Scales a rectangle about its center.
// LINT: Pixel coordinates fit `f32` precision.
#[allow(clippy::cast_precision_loss)]
fn scaled_rect(rect: &Rect, scale: f32) -> CanvasRect {
  let center_x = f32::midpoint(rect.left as f32, rect.right as f32);
  let center_y = f32::midpoint(rect.top as f32, rect.bottom as f32);
  let half_width = rect.width() as f32 * scale / 2.0;
  let half_height = rect.height() as f32 * scale / 2.0;

  CanvasRect::new(
    center_x - half_width,
    center_y - half_height,
    center_x + half_width,
    center_y + half_height,
  )
}

/// Converts an integer rectangle to a canvas rectangle.
// LINT: Pixel coordinates fit `f32` precision.
#[allow(clippy::cast_precision_loss)]
fn canvas_rect(rect: &Rect) -> CanvasRect {
  CanvasRect::new(
    rect.left as f32,
    rect.top as f32,
    rect.right as f32,
    rect.bottom as f32,
  )
}

/// Vertically centers a line of text of the given font size within the
/// rectangle, keeping its horizontal extent.
fn text_rect(rect: CanvasRect, font_size: f32) -> CanvasRect {
  let line_height = font_size * LINE_HEIGHT_FACTOR;
  let top = f32::midpoint(rect.top, rect.bottom) - line_height / 2.0;

  CanvasRect::new(rect.left, top, rect.right, top + line_height)
}

/// Opaque white with the given opacity.
fn white(opacity: f32) -> CanvasColor {
  CanvasColor::new(1.0, 1.0, 1.0, opacity)
}

/// Dark surface color (placeholder cards, badges, close buttons) with
/// the given opacity.
fn dark_surface(opacity: f32) -> CanvasColor {
  CanvasColor::new(0.08, 0.08, 0.10, 0.85 * opacity)
}

#[cfg(test)]
mod tests {
  use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
  };

  use image::RgbImage;
  use tokio::sync::mpsc::UnboundedReceiver;
  use tracing::Level;
  use wm_common::{ParsedConfig, StageManagerConfig};
  use wm_platform::{NativeWindow, NativeWindowWindowsExt, Point, Rect};

  use crate::{
    commands::container::attach_container,
    models::{Monitor, RootContainer, TilingWindow, Workspace},
    stage_manager::{
      intent::StageIntent,
      layout::{Scroll, StripLayout},
      reserved_width, StageManager,
    },
    traits::PositionGetters,
  };

  /// Windows `CREATE_NO_WINDOW` process creation flag, so helper
  /// processes never pop up a console window.
  const CREATE_NO_WINDOW: u32 = 0x0800_0000;

  /// Names of the stowed workspaces, in attach order (i.e. pile order).
  /// Seven piles overflow the capacity of six at 1080p, so the strip
  /// pages on wheel input.
  const STOWED_WORKSPACES: [&str; 7] = ["2", "3", "4", "5", "6", "7", "8"];

  /// Solid colors drawn by the test windows.
  #[derive(Clone, Copy)]
  enum Color {
    Red,
    Green,
    Blue,
  }

  /// Test windows and monitor metrics, as reported by the helper
  /// process.
  struct TestWindows {
    /// Handle of the first window (color toggles on a file trigger).
    hwnd_a: isize,

    /// Handle of the second window (stays blue).
    hwnd_b: isize,

    /// Physical bounds of the primary monitor.
    bounds: Rect,

    /// Physical working area of the primary monitor.
    working_area: Rect,

    /// DPI scale factor of the primary monitor.
    scale_factor: f32,

    /// Foreground window before the strip started.
    foreground: String,
  }

  /// The helper process owning the test windows; stopped gracefully or
  /// killed on drop, so no helper outlives the test even when it fails.
  struct WindowHelper {
    /// Scratch directory holding the helper's `stop` file trigger.
    dir: PathBuf,

    /// The helper process, until it exited.
    child: Option<Child>,
  }

  /// Everything the smoke test phases operate on.
  struct Fixture {
    /// Helper process owning the test windows.
    helper: WindowHelper,

    /// Test windows and monitor metrics.
    windows: TestWindows,

    /// Mock container tree.
    root: RootContainer,

    /// The displayed workspace, unaffected by the strip reservation.
    displayed: Workspace,

    /// Screen rect of the strip.
    strip_rect: Rect,

    /// Strip-local rect of the red window's pile (workspace "3", slot 1).
    pile_a: Rect,

    /// Strip-local rect of the blue window's pile (workspace "4", slot
    /// 2).
    pile_b: Rect,

    /// The stage manager under test.
    stage_manager: StageManager,

    /// Intents reported by the strip.
    intent_rx: UnboundedReceiver<StageIntent>,
  }

  /// Creates two small, non-activating `WinForms` windows (red and blue)
  /// parked next to the strip, cycling the first window's color to green
  /// while a `toggle` file exists, until a `stop` file is written.
  const WINDOWS_SCRIPT: &str = r#"param([string]$dir)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$src = @"
using System;
using System.Runtime.InteropServices;
using System.Windows.Forms;
public class NoActivateForm : Form {
  protected override bool ShowWithoutActivation { get { return true; } }
}
public static class Native {
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
"@
Add-Type -TypeDefinition $src -ReferencedAssemblies System.Windows.Forms
[void][Native]::SetProcessDpiAwarenessContext([IntPtr](-4))
function New-Form($title, $color, $x, $y) {
  $f = New-Object NoActivateForm
  $f.Text = $title
  $f.BackColor = $color
  $f.StartPosition = 'Manual'
  $f.FormBorderStyle = 'FixedSingle'
  $f.ClientSize = New-Object System.Drawing.Size(160, 100)
  $f.Location = New-Object System.Drawing.Point($x, $y)
  $f.Show()
  return $f
}
$fgBefore = [Native]::GetForegroundWindow()
$a = New-Form 'stage-smoke-A' ([System.Drawing.Color]::Red) 260 120
$b = New-Form 'stage-smoke-B' ([System.Drawing.Color]::Blue) 260 300
[System.Windows.Forms.Application]::DoEvents()
$fgAfter = [Native]::GetForegroundWindow()
$wa = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
$bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$dpi = [Native]::GetDpiForWindow($a.Handle)
"HWND_A=$($a.Handle) HWND_B=$($b.Handle) WA=$($wa.X),$($wa.Y),$($wa.Width),$($wa.Height) BOUNDS=$($bounds.X),$($bounds.Y),$($bounds.Width),$($bounds.Height) DPI=$dpi FG=$fgAfter FG_SAME=$($fgBefore -eq $fgAfter)" | Out-File -Encoding ascii "$dir\windows.txt"
while (-not (Test-Path "$dir\stop")) {
  if (Test-Path "$dir\toggle") { $a.BackColor = [System.Drawing.Color]::Lime } else { $a.BackColor = [System.Drawing.Color]::Red }
  [System.Windows.Forms.Application]::DoEvents()
  Start-Sleep -Milliseconds 40
}
$a.Close()
$b.Close()
"#;

  /// Waits up to a timeout for the strip window (class
  /// `GlazeWMStageStrip`) of the given process to be visible, hidden, or
  /// gone, and reports its state along with the current foreground
  /// window.
  const PROBE_SCRIPT: &str = r#"param([int]$targetPid, [int]$timeoutSec, [int]$wantVisible)
$src = @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class Probe {
  public delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lparam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hwnd, StringBuilder sb, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  public static IntPtr Find(uint pid) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      if (p == pid) {
        var cls = new StringBuilder(256); GetClassName(h, cls, 256);
        if (cls.ToString() == "GlazeWMStageStrip") { found = h; return false; }
      }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
"@
Add-Type -TypeDefinition $src
$sw = [Diagnostics.Stopwatch]::StartNew()
while ($sw.Elapsed.TotalSeconds -lt $timeoutSec) {
  $h = [Probe]::Find([uint32]$targetPid)
  if ($h -ne [IntPtr]::Zero) {
    $visible = [Probe]::IsWindowVisible($h)
    if (($wantVisible -eq 1 -and $visible) -or ($wantVisible -eq 0 -and -not $visible)) {
      "OK HWND=$h VISIBLE=$visible FG=$([Probe]::GetForegroundWindow())"
      exit 0
    }
  }
  if ($wantVisible -eq 2 -and $h -eq [IntPtr]::Zero) { "OK HWND=0 GONE FG=$([Probe]::GetForegroundWindow())"; exit 0 }
  Start-Sleep -Milliseconds 50
}
$h = [Probe]::Find([uint32]$targetPid)
if ($h -eq [IntPtr]::Zero) { "TIMEOUT HWND=0 FG=$([Probe]::GetForegroundWindow())" } else { "TIMEOUT HWND=$h VISIBLE=$([Probe]::IsWindowVisible($h)) FG=$([Probe]::GetForegroundWindow())" }
"#;

  /// Saves a screenshot of a screen region (physical pixels) as PNG.
  const SHOT_SCRIPT: &str = r#"param([string]$out, [int]$x, [int]$y, [int]$w, [int]$h)
Add-Type -AssemblyName System.Drawing
$src = @"
using System;
using System.Runtime.InteropServices;
public static class Dpi { [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx); }
"@
Add-Type -TypeDefinition $src
[void][Dpi]::SetProcessDpiAwarenessContext([IntPtr](-4))
$bmp = New-Object System.Drawing.Bitmap $w, $h
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size $w, $h))
$bmp.Save($out, [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose()
$bmp.Dispose()
"OK"
"#;

  /// Moves the cursor to a point, clicks, and restores the cursor;
  /// reports whether the foreground window stayed the same.
  const CLICK_SCRIPT: &str = r#"param([int]$x, [int]$y)
$src = @"
using System;
using System.Runtime.InteropServices;
public static class Input {
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
}
"@
Add-Type -TypeDefinition $src
[void][Input]::SetProcessDpiAwarenessContext([IntPtr](-4))
$fgBefore = [Input]::GetForegroundWindow()
$orig = New-Object Input+POINT
[void][Input]::GetCursorPos([ref]$orig)
[void][Input]::SetCursorPos($x, $y)
Start-Sleep -Milliseconds 200
[Input]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 60
[Input]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 150
[void][Input]::SetCursorPos($orig.X, $orig.Y)
"OK FG_SAME=$($fgBefore -eq [Input]::GetForegroundWindow())"
"#;

  /// Recreates the scratch directory with the helper scripts in it.
  fn prepare_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("glazewm-stage-smoke");

    if dir.exists() {
      fs::remove_dir_all(&dir).unwrap();
    }

    fs::create_dir_all(&dir).unwrap();

    for (name, script) in [
      ("windows.ps1", WINDOWS_SCRIPT),
      ("probe.ps1", PROBE_SCRIPT),
      ("shot.ps1", SHOT_SCRIPT),
      ("click.ps1", CLICK_SCRIPT),
    ] {
      fs::write(dir.join(name), script).unwrap();
    }

    dir
  }

  /// Runs a helper script and returns its standard output.
  fn run_script(dir: &Path, name: &str, args: &[&str]) -> String {
    let output = Command::new("powershell.exe")
      .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
      .arg(dir.join(name))
      .args(args)
      .creation_flags(CREATE_NO_WINDOW)
      .output()
      .unwrap();

    assert!(
      output.status.success(),
      "{name} failed: {}",
      String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8(output.stdout).unwrap()
  }

  /// Value of `key=` in a helper's key/value output line.
  fn value_of<'a>(output: &'a str, key: &str) -> &'a str {
    output
      .split_whitespace()
      .find_map(|token| token.strip_prefix(&format!("{key}=")))
      .unwrap_or_else(|| {
        panic!("'{key}' missing in helper output: {output}")
      })
  }

  /// Parses a helper's comma-separated `x,y,width,height` rectangle.
  fn parse_rect(values: &str) -> Rect {
    let parts: Vec<i32> = values
      .split(',')
      .map(|part| part.parse().unwrap())
      .collect();

    Rect::from_xy(parts[0], parts[1], parts[2], parts[3])
  }

  /// Polls `condition` until it holds, panicking after a bounded time.
  fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);

    while !condition() {
      assert!(Instant::now() < deadline, "timed out waiting for {what}");

      thread::sleep(Duration::from_millis(50));
    }
  }

  impl WindowHelper {
    /// Spawns the helper owning the two test windows and waits for its
    /// report.
    fn spawn(dir: &Path) -> (Self, TestWindows) {
      let child = Command::new("powershell.exe")
        .args([
          "-NoProfile",
          "-STA",
          "-ExecutionPolicy",
          "Bypass",
          "-File",
        ])
        .arg(dir.join("windows.ps1"))
        .arg("-dir")
        .arg(dir)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

      // Own the helper from here on, so a failing assertion below still
      // kills it.
      let helper = Self {
        dir: dir.to_path_buf(),
        child: Some(child),
      };

      // The report is written once both windows exist and were shown.
      let report_path = dir.join("windows.txt");
      wait_until("test windows to appear", || {
        fs::read_to_string(&report_path)
          .is_ok_and(|report| report.contains("FG_SAME="))
      });

      let report = fs::read_to_string(&report_path).unwrap();
      let hwnd =
        |key: &str| -> isize { value_of(&report, key).parse().unwrap() };

      assert_eq!(
        value_of(&report, "FG_SAME"),
        "True",
        "showing the test windows must not change the foreground window"
      );

      let windows = TestWindows {
        hwnd_a: hwnd("HWND_A"),
        hwnd_b: hwnd("HWND_B"),
        bounds: parse_rect(value_of(&report, "BOUNDS")),
        working_area: parse_rect(value_of(&report, "WA")),
        scale_factor: value_of(&report, "DPI").parse::<f32>().unwrap()
          / 96.0,
        foreground: value_of(&report, "FG").to_string(),
      };

      (helper, windows)
    }

    /// Signals the helper to close its windows and waits for it to
    /// exit.
    fn stop(&mut self) {
      fs::write(self.dir.join("stop"), b"").unwrap();

      let Some(mut child) = self.child.take() else {
        return;
      };

      wait_until("window helper to exit", || {
        child.try_wait().unwrap().is_some()
      });
    }
  }

  impl Drop for WindowHelper {
    fn drop(&mut self) {
      let _ = fs::write(self.dir.join("stop"), b"");

      if let Some(mut child) = self.child.take() {
        let _ = child.kill();
        let _ = child.wait();
      }
    }
  }

  /// Waits for the strip window of this process to be visible (`Some`),
  /// hidden, or gone (`None`); returns the probe output.
  fn probe(dir: &Path, want: Option<bool>) -> String {
    let want = match want {
      Some(true) => "1",
      Some(false) => "0",
      None => "2",
    };

    let output = run_script(
      dir,
      "probe.ps1",
      &[&std::process::id().to_string(), "10", want],
    );

    assert!(
      output.starts_with("OK"),
      "strip window did not reach the expected state: {output}"
    );

    output
  }

  /// Takes a screenshot of a physical screen region.
  fn screenshot(dir: &Path, rect: &Rect) -> RgbImage {
    let path = dir.join("shot.png");
    let output = run_script(
      dir,
      "shot.ps1",
      &[
        path.to_str().unwrap(),
        &rect.x().to_string(),
        &rect.y().to_string(),
        &rect.width().to_string(),
        &rect.height().to_string(),
      ],
    );

    assert!(output.starts_with("OK"), "{output}");

    image::load_from_memory(&fs::read(&path).unwrap())
      .unwrap()
      .to_rgb8()
  }

  /// Whether a pixel matches a test window color.
  fn is_color(pixel: [u8; 3], color: Color) -> bool {
    let [r, g, b] = pixel;

    match color {
      Color::Red => r > 180 && g < 90 && b < 90,
      Color::Green => g > 180 && r < 90 && b < 90,
      Color::Blue => b > 180 && r < 90 && g < 90,
    }
  }

  /// Fraction of pixels of a color in the center of a pile's front card
  /// (the card is tilted, so only its center is sampled). Piles are laid
  /// out in physical pixels already, so the card size is derived from the
  /// pile width (card width plus two stack offsets).
  fn color_fraction(shot: &RgbImage, pile: &Rect, color: Color) -> f64 {
    // Front card geometry in pile-relative physical pixels: the pile is
    // 194 logical px wide (card plus two stack offsets), the card 176 x
    // 112 logical px, sitting 16 logical px below the slot top.
    let pile_width = pile.width();
    let card_width = pile_width * 176 / 194;
    let card_height = card_width * 112 / 176;
    let card_x = pile.x() + (pile_width - card_width) / 2;
    let card_y = pile.y() + pile_width * 16 / 194;

    let left = card_x + card_width * 3 / 10;
    let top = card_y + card_height * 3 / 10;
    let right = card_x + card_width * 7 / 10;
    let bottom = card_y + card_height * 7 / 10;

    let mut matching = 0;
    let mut total = 0;

    for y in top..bottom {
      for x in left..right {
        total += 1;

        let pixel = shot
          .get_pixel(u32::try_from(x).unwrap(), u32::try_from(y).unwrap())
          .0;

        if is_color(pixel, color) {
          matching += 1;
        }
      }
    }

    f64::from(matching) / f64::from(total)
  }

  /// Simulates a hover and click at a screen point; returns whether the
  /// foreground window stayed the same.
  fn click(dir: &Path, point: &Point) -> bool {
    let output = run_script(
      dir,
      "click.ps1",
      &[&point.x.to_string(), &point.y.to_string()],
    );

    assert!(output.starts_with("OK"), "{output}");
    value_of(&output, "FG_SAME") == "True"
  }

  /// Waits for the next strip intent.
  fn recv_intent(
    intent_rx: &mut UnboundedReceiver<StageIntent>,
  ) -> StageIntent {
    let deadline = Instant::now() + Duration::from_secs(10);

    loop {
      if let Ok(intent) = intent_rx.try_recv() {
        return intent;
      }

      assert!(
        Instant::now() < deadline,
        "timed out waiting for a strip intent"
      );

      thread::sleep(Duration::from_millis(50));
    }
  }

  /// Builds the mock tree: a monitor with a displayed workspace "1" and
  /// seven stowed workspaces, the second and third holding the test
  /// windows (the first and last piles are edge-faded, so their pictures
  /// are dimmed and blurred).
  fn tree(
    windows: &TestWindows,
    window_a: &NativeWindow,
    window_b: &NativeWindow,
  ) -> (RootContainer, Workspace) {
    let displayed = Workspace::mock().name("1".to_string()).call();
    let mut workspaces = vec![displayed.clone()];

    for (index, name) in STOWED_WORKSPACES.iter().enumerate() {
      let native = match index {
        1 => Some(window_a.clone()),
        2 => Some(window_b.clone()),
        _ => None,
      };

      let window = TilingWindow::mock()
        .title(format!("smoke-{name}"))
        .maybe_native(native)
        .call();

      workspaces.push(
        Workspace::mock()
          .name((*name).to_string())
          .tiling_containers(vec![window.into()])
          .call(),
      );
    }

    let monitor = Monitor::mock()
      .device_name("DISPLAY1".to_string())
      .bounds(windows.bounds.clone())
      .working_area(windows.working_area.clone())
      .scale_factor(windows.scale_factor)
      .workspaces(workspaces)
      .call();

    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    (root, displayed)
  }

  /// Starts the helper, cloaks the test windows, builds the mock tree,
  /// and starts the strips; verifies the reservation and that the strip
  /// window appeared without taking the foreground.
  fn start_fixture() -> Fixture {
    let dir = prepare_dir();
    let (helper, windows) = WindowHelper::spawn(&dir);

    // Cloak the test windows through the WM's own path, as it does for
    // stowed workspaces: cloaked windows are invisible on screen but
    // must still feed the strip.
    let window_a = NativeWindow::from_handle(windows.hwnd_a);
    let window_b = NativeWindow::from_handle(windows.hwnd_b);
    window_a.set_cloaked(true).unwrap();
    window_b.set_cloaked(true).unwrap();
    assert!(!window_a.is_visible().unwrap());
    assert!(!window_b.is_visible().unwrap());

    let stage_config = StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    };
    let config = ParsedConfig {
      stage_manager: stage_config.clone(),
      ..ParsedConfig::default()
    };

    let (root, displayed) = tree(&windows, &window_a, &window_b);
    let working_area = windows.working_area.clone();
    let strip_width = reserved_width(&stage_config, windows.scale_factor);

    let mut stage_manager = StageManager::new();
    let intent_rx = stage_manager.take_intent_rx().unwrap();

    stage_manager.apply_config(&config);
    stage_manager.sync(&root, &stage_config);

    let monitor = root.monitors().pop().unwrap();
    assert_eq!(
      monitor.reserved_working_area(),
      Rect::from_ltrb(
        working_area.left + strip_width,
        working_area.top,
        working_area.right,
        working_area.bottom
      )
    );

    // The strip window appears on screen without becoming the foreground
    // window.
    let probe_output = probe(&dir, Some(true));
    println!("strip visible: {}", probe_output.trim());
    assert_eq!(value_of(&probe_output, "FG"), windows.foreground);

    let layout = StripLayout::new(
      &stage_config,
      windows.scale_factor,
      working_area.height(),
      STOWED_WORKSPACES.len(),
      Scroll::start(),
    );

    Fixture {
      helper,
      windows,
      root,
      displayed,
      strip_rect: Rect::from_xy(
        working_area.left,
        working_area.top,
        strip_width,
        working_area.height(),
      ),
      pile_a: layout.piles[1].rect.clone(),
      pile_b: layout.piles[2].rect.clone(),
      stage_manager,
      intent_rx,
    }
  }

  /// Verifies that the strip shows the cloaked windows' pictures and
  /// keeps refreshing them while the windows change.
  fn verify_pictures(fixture: &Fixture) {
    let dir = &fixture.helper.dir;

    // Wait for the appear animation and the captures.
    thread::sleep(Duration::from_millis(2000));

    let shot = screenshot(dir, &fixture.strip_rect);
    let red = color_fraction(&shot, &fixture.pile_a, Color::Red);
    let blue = color_fraction(&shot, &fixture.pile_b, Color::Blue);
    println!("picture colors: red={red:.2} blue={blue:.2}");
    assert!(red > 0.5, "workspace 3 should show the red window");
    assert!(blue > 0.5, "workspace 4 should show the blue window");

    // Live frames keep flowing while the window is cloaked: toggling the
    // window's color shows up in the strip.
    fs::write(dir.join("toggle"), b"").unwrap();
    thread::sleep(Duration::from_millis(1500));

    let shot = screenshot(dir, &fixture.strip_rect);
    let green = color_fraction(&shot, &fixture.pile_a, Color::Green);
    println!("after toggle: green={green:.2}");
    assert!(
      green > 0.5,
      "workspace 3 should show the window's new color"
    );
  }

  /// Screen point at the front card of a strip-local pile rect.
  fn screen_point(fixture: &Fixture, pile: &Rect) -> Point {
    let working_area = fixture.windows.working_area.clone();

    Point {
      x: working_area.left + pile.x() + pile.width() / 2,
      y: working_area.top + pile.y() + 60,
    }
  }

  /// Verifies that hovering and clicking a pile emits a `FocusWorkspace`
  /// intent, and that wheel input inside the strip pages it.
  fn verify_click_and_wheel(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let point = screen_point(fixture, &fixture.pile_a);

    assert!(click(&dir, &point));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after click: {intent:?}");
    assert_eq!(
      intent,
      StageIntent::FocusWorkspace {
        name: "3".to_string()
      }
    );

    // Wheel inside the strip pages it: the slot now shows another pile.
    let working_area = fixture.windows.working_area.clone();
    fixture.stage_manager.forward_wheel(
      &Point {
        x: working_area.left + 100,
        y: working_area.top + 500,
      },
      120,
    );
    thread::sleep(Duration::from_millis(1000));

    assert!(click(&dir, &point));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after wheel + click: {intent:?}");
    assert_eq!(
      intent,
      StageIntent::FocusWorkspace {
        name: "2".to_string()
      }
    );
  }

  /// Verifies that pausing hides the strip window and unpausing shows
  /// it again, without changing the foreground window.
  fn verify_pause(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();

    fixture.stage_manager.set_paused(true);
    println!("paused: {}", probe(&dir, Some(false)).trim());

    fixture.stage_manager.set_paused(false);
    let probe_output = probe(&dir, Some(true));
    println!("unpaused: {}", probe_output.trim());
    assert_eq!(value_of(&probe_output, "FG"), fixture.windows.foreground);

    // One screenshot of the strip for visual confirmation.
    screenshot(&dir, &fixture.strip_rect)
      .save(dir.join("strip.png"))
      .unwrap();
    println!("strip screenshot: {}", dir.join("strip.png").display());
  }

  /// Verifies that shutdown joins within budget, releases the
  /// reservation, destroys the strip window, and stops the helper.
  fn verify_shutdown(fixture: Fixture) {
    let Fixture {
      mut helper,
      windows,
      root,
      displayed,
      mut stage_manager,
      ..
    } = fixture;

    let dir = helper.dir.clone();
    let working_area = windows.working_area.clone();

    let started = Instant::now();
    stage_manager.shutdown(&root);
    let shutdown_time = started.elapsed();
    println!("shutdown took {shutdown_time:?}");
    assert!(shutdown_time < Duration::from_secs(2));

    assert_eq!(
      displayed.to_rect().unwrap(),
      Rect::from_ltrb(
        working_area.left,
        working_area.top,
        working_area.right,
        working_area.bottom
      )
    );

    let probe_output = probe(&dir, None);
    println!("after shutdown: {}", probe_output.trim());

    drop(stage_manager);
    helper.stop();
    println!("helper processes exited");
  }

  /// End-to-end smoke test of the stage strip runtime on the primary
  /// monitor (ignored: it shows two small test windows on the desktop).
  ///
  /// Drives the real `StageManager` with a mock tree whose two stowed
  /// workspaces hold the cloaked test windows, and verifies that the
  /// strip appears without taking the foreground, shows live pictures of
  /// the cloaked windows, emits a `FocusWorkspace` intent on click, pages
  /// on wheel input, hides while paused, and shuts down within budget.
  #[test]
  #[ignore = "shows test windows on the desktop; run explicitly with --ignored"]
  fn stage_runtime_smoke() {
    let _ = tracing_subscriber::fmt()
      .with_test_writer()
      .with_max_level(Level::DEBUG)
      .try_init();

    let mut fixture = start_fixture();

    verify_pictures(&fixture);
    verify_click_and_wheel(&mut fixture);
    verify_pause(&mut fixture);
    verify_shutdown(fixture);
  }
}
