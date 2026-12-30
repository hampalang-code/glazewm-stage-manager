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
    Arc, OnceLock,
  },
  thread::{self, JoinHandle},
  time::{Duration, Instant},
};

use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use wm_common::{StageManagerConfig, StripSide};
use wm_platform::{
  cursor_position, is_left_button_down,
  stage_capture::{self, WindowCaptureSession},
  wait_for_vsync, window_icon, Canvas, CanvasColor, CanvasRect,
  CanvasRoundedRect, CanvasTextAlign, CanvasTransform, CapturedFrame,
  Error, PictureBitmap, Point, Rect, StageCanvas, StripComInit,
  StripInput, StripWaker, StripWindow,
};

use super::{
  design_unit,
  flight::{self, FlightKind, FlightPose, FlightRequest},
  intent::StageIntent,
  live_card,
  presenter::{DrawOp, Presenter, StripGeometry},
  reserved_width,
  snapshot::{CardWindowSnapshot, MonitorStrip, StageSnapshot},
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

  /// A window flies into or out of its card (its screen rects are in
  /// physical screen pixels).
  Flight(FlightRequest),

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

  /// Forwards a window's flight to the strip of the given monitor.
  ///
  /// The command is a no-op when the monitor has no strip thread (e.g. its
  /// thread failed to start).
  pub(super) fn flight(&self, device_name: &str, request: FlightRequest) {
    if let Some(thread) = self
      .strips
      .iter()
      .find(|thread| thread.device_name == device_name)
    {
      thread.send(StripCommand::Flight(request));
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

/// Backoff of a window whose capture failed to start or whose still was
/// evicted.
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

/// A window picture flying between the stage and a card, on the strip
/// thread.
#[derive(Debug)]
struct Flight {
  /// ID of the flying window (its still is drawn, or the placeholder).
  window_id: Uuid,

  /// Strip-local rectangle of the window on the stage: its frame before
  /// it was minimized (into the card) or the rectangle it is restored to
  /// (out of the card).
  window_rect: Rect,

  /// Strip-local front layer rectangle of the window's card, resolved
  /// when the flight starts; `None` when the window has no visible card
  /// (the flight then goes to the strip's inner edge and fades).
  card_rect: Option<Rect>,

  /// Direction of the flight.
  kind: FlightKind,

  /// When the flight started.
  started: Instant,
}

impl Flight {
  /// Pose of the picture at `now`.
  fn pose(
    &self,
    inner_edge: &Rect,
    side: StripSide,
    now: Instant,
  ) -> FlightPose {
    let elapsed = now.saturating_duration_since(self.started);

    flight::pose(
      self.kind,
      &self.window_rect,
      self.card_rect.as_ref(),
      inner_edge,
      side,
      elapsed,
    )
  }

  /// Whether the flight has landed at `now`.
  fn is_finished(&self, now: Instant) -> bool {
    flight::is_finished(now.saturating_duration_since(self.started))
  }
}

/// Cached surface of placeholder card layers: a dark rounded rect of the
/// still size, with transparent corners.
struct CardSurface {
  /// Size of the surface in physical pixels; matches the still size.
  size: (u32, u32),

  /// The surface picture, drawn like a still.
  picture: PictureBitmap,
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
  /// Live capture sessions per window.
  captures: HashMap<Uuid, WindowCaptureSession>,

  /// Whether borderless (yellow-border-free) capture is available on this
  /// OS. When false (consumer Windows 10), only cloaked live cards are
  /// captured; visible windows get no session, because their capture
  /// session would draw the yellow border around them.
  borderless: bool,

  /// Still pictures per window.
  stills: HashMap<Uuid, Still>,

  /// Cached surface of placeholder card layers, for the current still
  /// size; `None` until a card needs it.
  placeholder_card: Option<CardSurface>,

  /// Icon pictures per window, for app icon overlays and placeholder
  /// fronts; `None` when the icon could not be resolved (not retried).
  icons: HashMap<Uuid, Option<PictureBitmap>>,

  /// Capture backoff per window.
  backoff: HashMap<Uuid, Retry>,

  /// When each live card's still was last refreshed, for the refresh
  /// throttle of cards that are not hovered.
  card_refresh: HashMap<Uuid, Instant>,

  /// Overlay window, canvas, and COM.
  surface: Surface,

  /// Pure UI state of the strip.
  presenter: Presenter,

  /// Config of the stage manager.
  config: StageManagerConfig,

  /// Latest snapshot of the monitor's strip.
  strip: MonitorStrip,

  /// Waker of the overlay window's message loop, shared with capture
  /// callbacks.
  waker: Arc<OnceLock<StripWaker>>,

  /// Size of still pictures, in physical pixels.
  still_size: (u32, u32),

  /// Whether the overlay window and canvas currently cover the monitor's
  /// whole working area (while a card is dragged or a window flies)
  /// instead of the strip rect.
  enlarged: bool,

  /// Window pictures flying between the stage and the cards, drawn above
  /// everything else.
  flights: Vec<Flight>,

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
    static BORDERLESS: OnceLock<bool> = OnceLock::new();

    let surface = Surface::new(&config, &strip, &waker)?;

    // Borderless (yellow-border-free) capture is requested once per
    // process; the first strip thread to start does it on its own thread
    // so the WM thread is never blocked. Without it (consumer Windows
    // 10), the strip only captures cloaked live cards: their indicator
    // border is not visible on screen, while a visible window's session
    // would draw a yellow border around it.
    let borderless = *BORDERLESS.get_or_init(|| {
      stage_capture::request_borderless().unwrap_or_else(|err| {
        warn!("Failed to request borderless window capture: {err}");
        false
      })
    });

    let presenter =
      Presenter::new(config.clone(), strip_geometry(&config, &strip));

    let still_size = card_size(&config, strip.scale_factor);

    let mut state = Self {
      captures: HashMap::new(),
      borderless,
      stills: HashMap::new(),
      placeholder_card: None,
      icons: HashMap::new(),
      backoff: HashMap::new(),
      card_refresh: HashMap::new(),
      surface,
      presenter,
      config,
      strip: strip.clone(),
      waker,
      still_size,
      enlarged: false,
      flights: Vec::new(),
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
    self.poll_drag(intent_tx);
    self.sync_window_rect()?;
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

          if paused {
            // A hidden strip cannot be dragged; end the drag so the
            // overlay window shrinks back to the strip rect.
            self.presenter.cancel_drag();
          }

          self.render.dirty = true;
        }
        StripCommand::Wheel {
          screen_x,
          screen_y,
          delta,
        } => self.on_wheel(screen_x, screen_y, delta),
        StripCommand::Flight(request) => self.start_flight(&request),
      }
    }

    Ok(shutdown)
  }

  /// Starts a window's flight: its card-side rectangle is resolved from
  /// the presenter's current cards (for a flight into a card, the
  /// snapshot that creates the card was applied first), and the window
  /// rectangle is converted from screen to strip-local coordinates.
  ///
  /// A flight into a card that has no card (yet) falls back to the strip's
  /// inner edge and fades out; a flight out of a card without one fades
  /// in from the inner edge.
  fn start_flight(&mut self, request: &FlightRequest) {
    let strip_rect = window_rect(&self.config, &self.strip);
    let to_local = |rect: &Rect| {
      Rect::from_xy(
        rect.x() - strip_rect.x(),
        rect.y() - strip_rect.y(),
        rect.width(),
        rect.height(),
      )
    };

    let card_rect = self.presenter.card_front_rect(request.window_id);

    if !self.borderless && request.kind == FlightKind::OutOfCard {
      // The window is about to be uncloaked. Close its cloaked live-card
      // session first: an active session would draw the yellow capture
      // border around the visible window.
      self.captures.remove(&request.window_id);
    }

    self.flights.push(Flight {
      window_id: request.window_id,
      window_rect: to_local(&request.window_rect),
      card_rect,
      kind: request.kind,
      started: Instant::now(),
    });

    self.render.dirty = true;
  }

  /// Applies a new snapshot of the monitor's strip, updating the overlay
  /// geometry when the monitor's working area or scale factor changed.
  fn apply_snapshot(&mut self, strip: MonitorStrip) -> Result<(), Error> {
    // LINT: Scale factors are exact config/OS values; an exact comparison
    // is intentional.
    #[allow(clippy::float_cmp)]
    let geometry_changed = strip.working_area != self.strip.working_area
      || strip.scale_factor != self.strip.scale_factor;

    let card_pictures: Vec<(Uuid, bool)> = strip
      .cards
      .iter()
      .flat_map(|card| card.windows.iter())
      .map(|window| {
        (
          window.window_id,
          self.stills.contains_key(&window.window_id),
        )
      })
      .collect();

    self.strip = strip.clone();
    self.presenter.apply_snapshot(strip);

    // Reconcile picture availability with the stills kept for cards.
    for (window_id, available) in card_pictures {
      self.presenter.set_picture_available(window_id, available);
    }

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
    self.enlarged = false;
    self.render.dirty = true;

    Ok(())
  }

  /// Origin of the strip rect minus the origin of the overlay window's
  /// current rect, in physical pixels: the offset subtracted from a
  /// window-local point to get a strip-local one.
  ///
  /// It is `(0, 0)` while the window covers the strip rect, and the
  /// strip's distance from the working area's top-left corner while the
  /// window is enlarged to the working area (non-zero for right-docked
  /// strips only).
  fn strip_offset(&self) -> (i32, i32) {
    let strip = window_rect(&self.config, &self.strip);
    let origin = if self.enlarged {
      &self.strip.working_area
    } else {
      &strip
    };

    (strip.x() - origin.x(), strip.y() - origin.y())
  }

  /// Matches the overlay window and canvas to the drag and flight state:
  /// while a card is dragged or a window flies between the stage and a
  /// card, they cover the monitor's whole working area, so the dragged
  /// card can follow the cursor anywhere on it and the flight picture can
  /// be drawn anywhere; otherwise they cover the strip rect.
  ///
  /// The presenter's coordinates stay strip-local: the frame is drawn
  /// translated by [`StripState::strip_offset`], and window-local input
  /// and polled cursor positions are converted to strip-local by
  /// subtracting it.
  fn sync_window_rect(&mut self) -> Result<(), Error> {
    let enlarged =
      self.presenter.is_dragging() || !self.flights.is_empty();

    if enlarged == self.enlarged {
      return Ok(());
    }

    let rect = if enlarged {
      self.strip.working_area.clone()
    } else {
      window_rect(&self.config, &self.strip)
    };

    self.surface.window.set_window_rect(
      rect.x(),
      rect.y(),
      rect.width(),
      rect.height(),
    )?;
    self.surface.canvas.resize(
      u32::try_from(rect.width())?,
      u32::try_from(rect.height())?,
    )?;
    self.enlarged = enlarged;
    self.render.dirty = true;

    Ok(())
  }

  /// Applies buffered overlay input to the presenter and reports the
  /// resulting intent, if any.
  ///
  /// Input coordinates are window-local; they are converted to strip-local
  /// coordinates by subtracting the window's offset from the strip rect
  /// (zero unless the window is enlarged to the working area).
  fn drain_input(&mut self, intent_tx: &UnboundedSender<StageIntent>) {
    let (offset_x, offset_y) = self.strip_offset();

    for input in self.surface.window.take_input() {
      match input {
        StripInput::CursorMove { x, y } => {
          self.presenter.on_cursor_move(x - offset_x, y - offset_y);
        }
        StripInput::CursorLeave => {
          self.presenter.on_cursor_leave();
        }
        StripInput::LeftButtonDown { x, y } => {
          self.presenter.on_cursor_move(x - offset_x, y - offset_y);
          self.presenter.on_button_down();
        }
        StripInput::LeftButtonUp { x, y } => {
          self.presenter.on_cursor_move(x - offset_x, y - offset_y);

          if let Some(intent) = self.presenter.on_button_up() {
            self.send_intent(intent, intent_tx);
          }
        }
        StripInput::RightButtonUp { x, y } => {
          self.show_context_menu(x, y, (offset_x, offset_y), intent_tx);
        }
      }

      self.render.dirty = true;
    }
  }

  /// Reports an intent to the WM thread, logging a closed receiver.
  fn send_intent(
    &self,
    intent: StageIntent,
    intent_tx: &UnboundedSender<StageIntent>,
  ) {
    if let Err(err) = intent_tx.send(intent) {
      debug!(
        "Stage strip for monitor {}: intent receiver is gone: {err}",
        self.device_name()
      );
    }
  }

  /// Labels of the card context menu, in order.
  const CONTEXT_MENU_ITEMS: [&'static str; 2] =
    ["Ungroup", "Close all windows"];

  /// Shows the context menu of the card under the given window-local
  /// point and reports the chosen action.
  ///
  /// `Ungroup` is enabled only while the card's stage has at least two
  /// applications; `Close all windows` closes every window of the card.
  /// Blocks the strip thread in the menu's own loop until the menu is
  /// dismissed.
  fn show_context_menu(
    &mut self,
    x: i32,
    y: i32,
    offset: (i32, i32),
    intent_tx: &UnboundedSender<StageIntent>,
  ) {
    let Some((app_keys, window_ids)) = self
      .presenter
      .context_menu_target(x - offset.0, y - offset.1)
    else {
      return;
    };

    let can_ungroup = app_keys.len() >= 2;

    let chosen = self.surface.window.show_context_menu(
      &Self::CONTEXT_MENU_ITEMS,
      &[can_ungroup, true],
      x,
      y,
    );

    match chosen {
      Ok(Some(0)) => {
        self.send_intent(StageIntent::UngroupCard { app_keys }, intent_tx);
      }
      Ok(Some(_)) => {
        self.send_intent(
          StageIntent::CloseWindows { window_ids },
          intent_tx,
        );
      }
      Ok(None) => {}
      Err(err) => debug!(
        "Stage strip for monitor {}: context menu failed: {err}",
        self.device_name()
      ),
    }
  }

  /// Follows the cursor while a card is pressed or dragged.
  ///
  /// The cursor position and the left button state are polled as soon as a
  /// card is pressed, not only once it is dragged: a quick movement out of
  /// the overlay window can be coalesced by Windows into a single move
  /// that lies outside the window and is never delivered, so the drag has
  /// to be able to start from a polled position. Once dragging, the
  /// overlay window covers the working area, so a release inside the
  /// working area usually arrives as `LeftButtonUp` input first and ends
  /// the drag there, while a release outside the window (the taskbar or
  /// another monitor) only ends the drag here. Either way the presenter's
  /// `on_button_up` yields the intent at most once. A release inside the
  /// window that the input already handled leaves nothing for the poll.
  fn poll_drag(&mut self, intent_tx: &UnboundedSender<StageIntent>) {
    if !self.presenter.is_pressed() {
      return;
    }

    // The polled cursor is in screen coordinates; the presenter works in
    // strip-local ones (origin at the strip rect's top-left), which on a
    // monitor that does not start at (0, 0) differ from the overlay
    // window's input offset.
    let strip = window_rect(&self.config, &self.strip);

    match cursor_position() {
      Ok(cursor) => {
        let (x, y) = strip_local_cursor(&cursor, &strip);
        self.presenter.on_cursor_move(x, y);
      }
      Err(err) => debug!(
        "Stage strip for monitor {}: cursor position unavailable: {err}",
        self.device_name()
      ),
    }

    self.render.dirty = true;

    if is_left_button_down() {
      return;
    }

    if let Some(intent) = self.presenter.on_button_up() {
      self.send_intent(intent, intent_tx);
    }
  }

  /// Scrolls the strip for a wheel event inside the overlay window,
  /// unless the WM is paused, the strip is hidden, or a card is dragged.
  fn on_wheel(&mut self, screen_x: i32, screen_y: i32, delta: i32) {
    let inside =
      window_rect(&self.config, &self.strip).contains_point(&Point {
        x: screen_x,
        y: screen_y,
      });

    if self.paused
      || self.presenter.is_dragging()
      || !self.presenter.is_strip_visible()
      || !inside
    {
      return;
    }

    self.presenter.on_wheel(delta);
    self.render.dirty = true;
  }

  /// Polls every live capture session.
  ///
  /// Every arriving frame refreshes its window's still; a window that is
  /// a current card also gets its picture availability updated. A frame
  /// of a live card — a card whose capture session runs — is taken at most
  /// once per `LIVE_CARD_FRAME_INTERVAL` unless its card is hovered, so
  /// several live cards keep the strip at about 15 fps while a hovered
  /// card follows every frame; a frame left in the pool delays the next
  /// delivery until it is taken, which paces the session too.
  fn poll_frames(&mut self) -> Result<(), Error> {
    let now = Instant::now();
    let corner_radius = visuals::CORNER_RADIUS
      * design_unit(&self.config, self.strip.scale_factor);
    let hovered =
      self.presenter.hovered_app_keys().map(<[String]>::to_vec);

    let Self {
      captures,
      stills,
      surface,
      presenter,
      backoff,
      card_refresh,
      still_size,
      render,
      strip,
      ..
    } = self;

    let is_live: HashSet<Uuid> = strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .collect();
    let card_of = |window_id: Uuid| {
      strip.cards.iter().find(|card| {
        card
          .windows
          .iter()
          .any(|window| window.window_id == window_id)
      })
    };

    let device_name = strip.device_name.as_str();
    let mut changed = false;

    for (window_id, capture) in captures.iter() {
      let card = card_of(*window_id);
      let is_live_card = card.is_some() && is_live.contains(window_id);

      if is_live_card {
        let is_hovered = card.is_some_and(|card| {
          hovered.as_deref() == Some(card.app_keys.as_slice())
        });

        if !live_card::card_frame_due(
          card_refresh.get(window_id).copied(),
          now,
          is_hovered,
        ) {
          continue;
        }
      }

      let Some(frame) = capture.latest_frame() else {
        continue;
      };

      match store_still(
        &surface.canvas,
        stills,
        *window_id,
        &frame,
        *still_size,
        corner_radius,
        now,
      ) {
        Ok(()) => {
          if card.is_some() {
            presenter.set_picture_available(*window_id, true);
          }

          if is_live_card {
            card_refresh.insert(*window_id, now);
          }

          backoff.remove(window_id);
          changed = true;
        }
        Err(Error::DeviceLost) => return Err(Error::DeviceLost),
        Err(err) => debug!(
          "Stage strip for monitor {device_name}: could not store the \
           picture of window '{window_id}': {err}"
        ),
      }
    }

    if changed {
      render.dirty = true;
    }

    Ok(())
  }

  /// Reconciles the capture plan with the strip's snapshot.
  ///
  /// Windows gone from the snapshot are dropped everywhere. Every live
  /// window of the displayed workspace gets a live session whose frames
  /// refresh its still; sessions of windows that are no longer live are
  /// closed. Captures that fail to start back off exponentially.
  fn reconcile_captures(&mut self) -> Result<(), Error> {
    self.forget_windows();
    self.retarget_captures();
    self.start_captures();
    self.ensure_icons()?;
    self.ensure_placeholder_card()?;
    self.evict_stills();

    Ok(())
  }

  /// Creates the cached placeholder card surface for the current still
  /// size, unless a surface of that size is already cached.
  ///
  /// Placeholder layers (windows without a still) draw this surface like
  /// a still, so their rounded corners are baked into the picture and the
  /// card tilts about its outer edge without an axis-aligned clip. The
  /// surface is created outside any open frame.
  fn ensure_placeholder_card(&mut self) -> Result<(), Error> {
    let is_current = self
      .placeholder_card
      .as_ref()
      .is_some_and(|surface| surface.size == self.still_size);

    if is_current || self.strip.cards.is_empty() {
      return Ok(());
    }

    let unit = design_unit(&self.config, self.strip.scale_factor);
    let picture = self.surface.canvas.create_card_surface(
      self.still_size.0,
      self.still_size.1,
      visuals::CORNER_RADIUS * unit,
      dark_surface_color(),
    )?;

    self.placeholder_card = Some(CardSurface {
      size: self.still_size,
      picture,
    });

    Ok(())
  }

  /// Drops the captures, stills, icons, and backoff of windows that are
  /// neither a window of a card nor a live window in the snapshot
  /// anymore.
  fn forget_windows(&mut self) {
    let mut live: HashSet<Uuid> = self
      .strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .collect();
    live.extend(
      self
        .strip
        .cards
        .iter()
        .flat_map(|card| card.windows.iter())
        .map(|window| window.window_id),
    );

    self
      .captures
      .retain(|window_id, _| live.contains(window_id));
    self.backoff.retain(|window_id, _| live.contains(window_id));
    self
      .card_refresh
      .retain(|window_id, _| live.contains(window_id));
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

  /// IDs of the windows that get a capture session.
  fn capture_window_ids(&self) -> HashSet<Uuid> {
    capture_window_ids(&self.strip, self.borderless)
  }

  /// Closes sessions of windows that are no longer captured.
  fn retarget_captures(&mut self) {
    let live = self.capture_window_ids();

    let closed: Vec<Uuid> = self
      .captures
      .keys()
      .copied()
      .filter(|window_id| !live.contains(window_id))
      .collect();

    for window_id in closed {
      self.captures.remove(&window_id);
    }
  }

  /// Starts the missing live capture sessions of captured windows.
  /// Windows backing off from a failed capture are skipped until their
  /// retry is due.
  fn start_captures(&mut self) {
    let now = Instant::now();
    let wanted = self.capture_window_ids();

    let live: Vec<Uuid> = self
      .strip
      .live_windows
      .iter()
      .map(|window| window.window_id)
      .filter(|window_id| wanted.contains(window_id))
      .filter(|window_id| !self.captures.contains_key(window_id))
      .filter(|window_id| {
        self
          .backoff
          .get(window_id)
          .is_none_or(|retry| now >= retry.retry_at)
      })
      .collect();

    for window_id in live {
      self.start_capture(window_id);
    }
  }

  /// Starts a live capture session for a live window; a failed start is
  /// logged and backed off.
  fn start_capture(&mut self, window_id: Uuid) {
    let Some(hwnd) = self
      .strip
      .live_windows
      .iter()
      .find(|window| window.window_id == window_id)
      .map(|window| window.native_window_id.0)
    else {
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
      hwnd,
      &self.surface.canvas.d3d_device(),
      on_frame,
      self.borderless,
    );

    match started {
      Ok(session) => {
        self.captures.insert(window_id, session);
      }
      Err(err) => {
        debug!(
          "Stage strip for monitor {}: capture of window '{}' failed to \
           start: {err}",
          self.device_name(),
          window_id
        );
        schedule_retry(&mut self.backoff, window_id);
      }
    }
  }

  /// Resolves the icons of the card windows that are drawn with one, once
  /// per window: each card's front window (the centered icon of a
  /// placeholder front layer and the first corner overlay) and, for a
  /// group card, the front window of each of its other applications
  /// (their corner overlays).
  fn ensure_icons(&mut self) -> Result<(), Error> {
    let mut wanted: Vec<&CardWindowSnapshot> = Vec::new();

    for card in &self.strip.cards {
      let app_fronts = card.app_keys.iter().filter_map(|app_key| {
        card
          .windows
          .iter()
          .find(|window| &window.app_key == app_key)
      });

      for window in card.windows.iter().take(1).chain(app_fronts) {
        let is_new = !wanted
          .iter()
          .any(|known| known.window_id == window.window_id);

        if is_new {
          wanted.push(window);
        }
      }
    }

    for window in wanted {
      if self.icons.contains_key(&window.window_id) {
        continue;
      }

      let icon = window_icon(window.native_window_id.0)
        .and_then(|icon| self.surface.canvas.picture_from_icon(&icon));

      let icon = match icon {
        Ok(picture) => Some(picture),
        Err(Error::DeviceLost) => return Err(Error::DeviceLost),
        Err(err) => {
          debug!(
            "Stage strip for monitor {}: icon of window '{}' is \
             unavailable: {err}",
            self.device_name(),
            window.window_id
          );
          None
        }
      };

      self.icons.insert(window.window_id, icon);
    }

    Ok(())
  }

  /// Evicts the least recently used stills beyond `MAX_STILLS`. Stills of
  /// any window of a current card are kept, as they are the only pictures
  /// a card layer can show; evicted windows are recaptured at the slowest
  /// retry rate.
  fn evict_stills(&mut self) {
    let on_card: HashSet<Uuid> = self
      .strip
      .cards
      .iter()
      .flat_map(|card| card.windows.iter())
      .map(|window| window.window_id)
      .collect();

    while self.stills.len() > MAX_STILLS {
      let oldest = self
        .stills
        .iter()
        .filter(|(window_id, _)| !on_card.contains(window_id))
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
  /// or an animation (or flight) is running, then matches the overlay
  /// window's visibility to the strip's state.
  ///
  /// Window flights are appended after the presenter's drawing
  /// instructions, so they are drawn above every card and above a dragged
  /// card; the presenter itself knows nothing about flights.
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

    // Flights that landed are dropped before the frame is built.
    self.flights.retain(|flight| !flight.is_finished(now));

    let frame = self.presenter.frame(dt);
    let mut ops = frame.ops;
    ops.extend(self.flight_ops(now));
    self.render.animating = frame.is_animating || !self.flights.is_empty();

    let (offset_x, offset_y) = self.strip_offset();
    self.update_input_region(&ops, (offset_x, offset_y));

    let painter = FramePainter {
      stills: &self.stills,
      placeholder: self
        .placeholder_card
        .as_ref()
        .map(|surface| &surface.picture),
      icons: &self.icons,
      is_right_docked: self.config.side == StripSide::Right,
      unit: design_unit(&self.config, self.strip.scale_factor),
      offset: (offset_x, offset_y),
    };

    let mut canvas = self.surface.canvas.begin()?;
    let drawn = painter.draw_frame(&mut canvas, &ops);
    let presented = canvas.end_and_present();
    let result = drawn.and(presented);

    for op in &ops {
      if let DrawOp::Card {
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

  /// Drawing instructions of the active flights at `now`, one per flight.
  ///
  /// A flight draws like a card layer of the flying window: its still, or
  /// the placeholder surface with the centered icon when the window has
  /// no still, into the interpolated rectangle with the interpolated tilt
  /// about the rectangle's outer edge and the flight's opacity.
  fn flight_ops(&self, now: Instant) -> Vec<DrawOp> {
    if self.flights.is_empty() {
      return Vec::new();
    }

    let inner_edge = self.presenter.inner_edge_rect();
    let side = self.config.side;

    self
      .flights
      .iter()
      .map(|flight| {
        let pose = flight.pose(&inner_edge, side, now);

        DrawOp::Card {
          window_id: flight.window_id,
          rect: pose.rect,
          tilt_deg: pose.tilt_deg,
          scale: 1.0,
          opacity: pose.opacity,
          has_picture: self.stills.contains_key(&flight.window_id),
          blur: false,
          is_front: true,
        }
      })
      .collect()
  }

  /// Applies the frame's input region to the overlay window.
  ///
  /// While a card is dragged, the whole (enlarged) window stays
  /// interactive and has no region. Otherwise the region is the union of
  /// the frame's drawn bounds and the visible cards' hit rectangles, so
  /// every point outside them passes clicks through to the window
  /// underneath (e.g. the desktop). The region is applied before the
  /// frame is committed, because it clips drawing as well as input.
  fn update_input_region(&self, ops: &[DrawOp], offset: (i32, i32)) {
    let result = if self.presenter.is_dragging() {
      self.surface.window.clear_input_region()
    } else {
      let rects = input_region_rects(
        ops,
        &self.presenter.interactive_rects(),
        offset,
      );

      self.surface.window.set_input_region(&rects)
    };

    if let Err(err) = result {
      warn!(
        "Stage strip for monitor {}: could not update the input region: \
         {err}",
        self.device_name()
      );
    }
  }

  /// Shows the overlay window once a frame was rendered when the strip
  /// has something to draw — cards, a card fading out, a dragged card, or
  /// a flight — and hides it (clearing the input region) while the strip
  /// is invisible, the WM is paused, or there is nothing to draw.
  fn update_visibility(&mut self) {
    let has_content = self.presenter.has_content()
      || self.presenter.is_dragging()
      || !self.flights.is_empty();
    let want_visible =
      self.presenter.is_strip_visible() && !self.paused && has_content;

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

      if let Err(err) = self.surface.window.clear_input_region() {
        debug!(
          "Stage strip for monitor {}: could not clear the input region: \
           {err}",
          self.device_name()
        );
      }

      self.render.shown = false;
    }
  }

  /// Waits for input or a wake: until the next vblank while animating or
  /// dragging a card (dispatching pending input without blocking, so the
  /// cursor poll keeps running), otherwise up to the idle timeout.
  /// Returns whether the message loop is still running.
  fn wait(&self) -> bool {
    let pumped = if self.render.animating || self.presenter.is_pressed() {
      if let Err(err) = wait_for_vsync() {
        debug!("Vsync wait failed: {err}");
      }

      StripWindow::pump_messages(0)
    } else {
      StripWindow::pump_messages(IDLE_WAIT_MS)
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
///
/// The still gets transparent rounded corners of `corner_radius`, so it
/// can be drawn with a perspective transform without an axis-aligned
/// clip.
fn store_still(
  canvas: &StageCanvas,
  stills: &mut HashMap<Uuid, Still>,
  window_id: Uuid,
  frame: &CapturedFrame,
  size: (u32, u32),
  corner_radius: f32,
  now: Instant,
) -> Result<(), Error> {
  if let Some(still) = stills.get_mut(&window_id) {
    canvas.copy_frame_into_still(frame, &still.picture, corner_radius)?;
    still.last_used = now;
    return Ok(());
  }

  let picture = canvas.create_still(size.0, size.1)?;
  canvas.copy_frame_into_still(frame, &picture, corner_radius)?;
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
    waker,
    paused,
    shown,
    surface,
    borderless,
  ) = {
    let StripState {
      presenter,
      config,
      strip,
      waker,
      paused,
      render,
      surface,
      borderless,
      ..
    } = state;

    (
      presenter,
      config,
      strip,
      waker,
      paused,
      render.shown,
      surface,
      borderless,
    )
  };

  for card in &strip.cards {
    for window in &card.windows {
      presenter.set_picture_available(window.window_id, false);
    }
  }

  for live in &strip.live_windows {
    presenter.set_picture_available(live.window_id, false);
  }

  // The geometry change that may have failed before the device was lost
  // is re-applied on the new presenter state.
  presenter.set_geometry(strip_geometry(&config, &strip));

  let surface = surface.rebuild_canvas(&config, &strip)?;

  Ok(StripState {
    captures: HashMap::new(),
    borderless,
    stills: HashMap::new(),
    placeholder_card: None,
    icons: HashMap::new(),
    backoff: HashMap::new(),
    card_refresh: HashMap::new(),
    surface,
    presenter,
    still_size: card_size(&config, strip.scale_factor),
    config,
    strip,
    waker,
    // The rebuilt canvas covers the strip rect again; flights in progress
    // are dropped with the pictures they drew.
    enlarged: false,
    flights: Vec::new(),
    paused,
    render: RenderState {
      dirty: true,
      animating: false,
      shown,
      last_tick: Instant::now(),
    },
  })
}

/// Converts a screen position (e.g. the polled cursor) to the strip's
/// local coordinates, whose origin is the strip rect's top-left. The
/// overlay window's input offset (`StripState::strip_offset`) must not be
/// used for this: it is zero for a left-docked strip even when the monitor
/// lies above or left of the primary one.
fn strip_local_cursor(cursor: &Point, strip: &Rect) -> (i32, i32) {
  (cursor.x - strip.x(), cursor.y - strip.y())
}

/// Screen rect of the strip (the reserved strip at the screen edge).
///
/// The overlay window covers this rect, except while a card is dragged:
/// then it is enlarged to the monitor's working area (see
/// `StripState::sync_drag_window`).
fn window_rect(config: &StageManagerConfig, strip: &MonitorStrip) -> Rect {
  let width = reserved_width(config, strip.scale_factor);
  let working_area = &strip.working_area;

  let x = match config.side {
    StripSide::Left => working_area.left,
    StripSide::Right => working_area.right - width,
  };

  Rect::from_xy(x, working_area.top, width, working_area.height())
}

/// Padding of every input-region rectangle, in physical pixels, so the
/// anti-aliased edges of drawn cards and icons are never clipped by the
/// window region.
const INPUT_REGION_PADDING: i32 = 1;

/// Window-local rectangles that make up the strip window's input region
/// for a frame with the given drawing instructions and interactive (card
/// hit) rectangles, both in strip-local coordinates.
///
/// The region is the union of everything the frame draws — each card
/// layer scaled about its center, app icons, and close buttons — and
/// every visible card's hit rectangle, so nothing drawn is clipped (the
/// window region clips drawing and input together) and every clickable
/// card keeps receiving input regardless of its appear animation. The
/// stage highlight is ignored: it is only drawn while a card is dragged,
/// when the whole window stays interactive instead of being shaped.
///
/// The rectangles are translated by `offset` (the strip rect minus the
/// window rect, non-zero for an enlarged right-docked strip) and padded
/// by [`INPUT_REGION_PADDING`] on every side.
fn input_region_rects(
  ops: &[DrawOp],
  hit_rects: &[Rect],
  offset: (i32, i32),
) -> Vec<Rect> {
  let mut rects = Vec::with_capacity(ops.len() + hit_rects.len());

  for op in ops {
    match op {
      DrawOp::Card { rect, scale, .. } => {
        rects.push(scaled_bounds(rect, *scale));
      }
      DrawOp::AppIcon { rect, .. } | DrawOp::CloseButton { rect, .. } => {
        rects.push(rect.clone());
      }
      DrawOp::StageHighlight { .. } => {}
    }
  }

  rects.extend_from_slice(hit_rects);

  rects
    .into_iter()
    .map(|rect| {
      Rect::from_ltrb(
        rect.left + offset.0 - INPUT_REGION_PADDING,
        rect.top + offset.1 - INPUT_REGION_PADDING,
        rect.right + offset.0 + INPUT_REGION_PADDING,
        rect.bottom + offset.1 + INPUT_REGION_PADDING,
      )
    })
    .collect()
}

/// Integer bounds of a card layer drawn with the given scale: the layer
/// rectangle scaled about its center (the same scaling the renderer
/// applies), rounded outwards to whole pixels.
// LINT: Pixel coordinates fit in `f32`; the casts are bounded.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scaled_bounds(rect: &Rect, scale: f32) -> Rect {
  let scaled = scaled_rect(rect, scale);

  Rect::from_ltrb(
    scaled.left.floor() as i32,
    scaled.top.floor() as i32,
    scaled.right.ceil() as i32,
    scaled.bottom.ceil() as i32,
  )
}

/// Geometry of the strip: its reserved size and the monitor's working
/// area, both in strip-local physical pixels.
fn strip_geometry(
  config: &StageManagerConfig,
  strip: &MonitorStrip,
) -> StripGeometry {
  let rect = window_rect(config, strip);

  StripGeometry {
    width: rect.width(),
    height: rect.height(),
    scale_factor: strip.scale_factor,
    working_area: Rect::from_xy(
      strip.working_area.left - rect.left,
      strip.working_area.top - rect.top,
      strip.working_area.width(),
      strip.working_area.height(),
    ),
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

/// Picture sources and metrics needed to draw a frame.
struct FramePainter<'a> {
  /// Still pictures by window ID.
  stills: &'a HashMap<Uuid, Still>,

  /// Cached dark surface of placeholder card layers, if one exists.
  placeholder: Option<&'a PictureBitmap>,

  /// Icon pictures by window ID, for placeholders.
  icons: &'a HashMap<Uuid, Option<PictureBitmap>>,

  /// Whether the strip is docked to the right side of the screen, which
  /// puts each card's outer edge (its tilt pivot) on the right.
  is_right_docked: bool,

  /// Design unit of the strip: the monitor's scale factor multiplied by
  /// the `card_width` ratio (see [`design_unit`]).
  unit: f32,

  /// Translation from strip-local coordinates to overlay window
  /// coordinates, in physical pixels: `(0, 0)` while the window covers
  /// the strip rect, the strip's offset inside the working area while the
  /// window is enlarged to the working area during a drag.
  offset: (i32, i32),
}

/// Unpacked style of a `DrawOp::Card`, minus its rectangle and window ID.
#[derive(Clone, Copy)]
struct CardStyle {
  /// Signed tilt around the vertical axis, in degrees.
  tilt_deg: f32,

  /// Scale applied about the rectangle's center.
  scale: f32,

  /// Opacity (0..=1).
  opacity: f32,

  /// Whether a still is available for the window.
  has_picture: bool,

  /// Whether the layer is blurred (edge fade).
  blur: bool,

  /// Whether the layer is the card's front layer.
  is_front: bool,
}

impl FramePainter<'_> {
  /// Draws the ops of one frame, in order, onto a cleared canvas.
  ///
  /// Every op is in strip-local coordinates and is translated into the
  /// overlay window by the frame's [`FramePainter::offset`].
  fn draw_frame(
    &self,
    canvas: &mut Canvas<'_>,
    ops: &[DrawOp],
  ) -> Result<(), Error> {
    canvas.clear();

    for op in ops {
      match op {
        DrawOp::Card {
          window_id,
          rect,
          tilt_deg,
          scale,
          opacity,
          has_picture,
          blur,
          is_front,
        } => {
          self.draw_card(
            canvas,
            window_id,
            rect,
            CardStyle {
              tilt_deg: *tilt_deg,
              scale: *scale,
              opacity: *opacity,
              has_picture: *has_picture,
              blur: *blur,
              is_front: *is_front,
            },
          )?;
        }
        DrawOp::AppIcon {
          window_id,
          rect,
          opacity,
        } => {
          if let Some(icon) =
            self.icons.get(window_id).and_then(Option::as_ref)
          {
            canvas.draw_picture(
              icon,
              &self.canvas_rect(rect),
              None,
              *opacity,
              None,
              None,
            )?;
          }
        }
        DrawOp::CloseButton { rect, opacity } => {
          draw_close_button(canvas, self.canvas_rect(rect), *opacity)?;
        }
        DrawOp::StageHighlight { rect } => {
          canvas.stroke_rounded_rect(
            &CanvasRoundedRect::new(
              self.canvas_rect(rect),
              visuals::CORNER_RADIUS * self.unit,
            ),
            visuals::STAGE_HIGHLIGHT_WIDTH * self.unit,
            highlight_color(),
          )?;
        }
      }
    }

    Ok(())
  }

  /// Converts a strip-local rectangle to a canvas rectangle, translated
  /// into the overlay window's coordinates.
  fn canvas_rect(&self, rect: &Rect) -> CanvasRect {
    translate_canvas_rect(canvas_rect(rect), self.offset)
  }

  /// Scales a strip-local rectangle about its center and converts it to a
  /// canvas rectangle, translated into the overlay window's coordinates.
  fn scaled_rect(&self, rect: &Rect, scale: f32) -> CanvasRect {
    translate_canvas_rect(scaled_rect(rect, scale), self.offset)
  }

  /// Draws one card layer: its still, or the cached dark placeholder
  /// surface. The front placeholder layer additionally shows the front
  /// window's icon centered.
  ///
  /// The picture is scaled about the layer's center and tilted about its
  /// outer edge (the left edge of a left-docked strip, the right edge of
  /// a right-docked strip) with perspective, so the inner edge recedes.
  /// Rounded corners are baked into the pictures, so no clip is used (an
  /// axis-aligned clip would truncate the perspective quad).
  fn draw_card(
    &self,
    canvas: &mut Canvas<'_>,
    window_id: &Uuid,
    rect: &Rect,
    style: CardStyle,
  ) -> Result<(), Error> {
    let CardStyle {
      tilt_deg,
      scale,
      opacity,
      has_picture,
      blur,
      is_front,
    } = style;

    let dest = self.scaled_rect(rect, scale);
    let pivot_x = if self.is_right_docked {
      dest.right
    } else {
      dest.left
    };
    let transform = CanvasTransform::y_rotation(
      tilt_deg,
      pivot_x,
      f32::midpoint(dest.top, dest.bottom),
      visuals::PERSPECTIVE_DISTANCE * self.unit,
    );
    let blur_sigma = blur.then_some(visuals::BLUR_SIGMA * self.unit);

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
        None,
        blur_sigma,
      );
    }

    if let Some(placeholder) = self.placeholder {
      canvas.draw_picture(
        placeholder,
        &dest,
        Some(&transform),
        opacity,
        None,
        blur_sigma,
      )?;
    }

    if is_front {
      if let Some(icon) =
        self.icons.get(window_id).and_then(Option::as_ref)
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
          None,
          None,
        )?;
      }
    }

    Ok(())
  }
}

/// Draws a close button: a filled circle with a centered `×`.
fn draw_close_button(
  canvas: &mut Canvas<'_>,
  bounds: CanvasRect,
  opacity: f32,
) -> Result<(), Error> {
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

/// Translates a canvas rectangle by an integer offset.
// LINT: Pixel coordinates fit `f32` precision.
#[allow(clippy::cast_precision_loss)]
fn translate_canvas_rect(
  rect: CanvasRect,
  offset: (i32, i32),
) -> CanvasRect {
  let (dx, dy) = (offset.0 as f32, offset.1 as f32);

  CanvasRect::new(
    rect.left + dx,
    rect.top + dy,
    rect.right + dx,
    rect.bottom + dy,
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

/// Base color of dark surfaces (placeholder card layers, close buttons) at
/// full opacity.
fn dark_surface_color() -> CanvasColor {
  CanvasColor::new(0.08, 0.08, 0.10, 0.85)
}

/// Light-blue color of the stage outline (and of the stage highlight).
fn highlight_color() -> CanvasColor {
  CanvasColor::new(0.40, 0.64, 1.0, 0.95)
}

/// Dark surface color (close buttons) with the given opacity.
fn dark_surface(opacity: f32) -> CanvasColor {
  let base = dark_surface_color();

  CanvasColor::new(base.r, base.g, base.b, base.a * opacity)
}

/// IDs of the windows that get a capture session.
///
/// With borderless capture, every live window of the displayed workspace
/// (non-minimized windows and live cards) is captured, so its still is
/// fresh when it minimizes. Without borderless capture (consumer Windows
/// 10), only live cards are captured: a visible window's session would
/// draw the yellow capture border around it, while a cloaked live card's
/// session draws no visible border.
fn capture_window_ids(
  strip: &MonitorStrip,
  borderless: bool,
) -> HashSet<Uuid> {
  let live = strip.live_windows.iter().map(|window| window.window_id);

  if borderless {
    return live.collect();
  }

  let cards: HashSet<Uuid> = strip
    .cards
    .iter()
    .flat_map(|card| card.windows.iter())
    .map(|window| window.window_id)
    .collect();

  live.filter(|window_id| cards.contains(window_id)).collect()
}

#[cfg(test)]
mod tests {
  use std::{
    collections::HashSet,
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
  use wm_common::{ParsedConfig, StageManagerConfig, WindowState};
  use wm_platform::{
    Dispatcher, NativeWindow, NativeWindowWindowsExt, Point, Rect,
    WindowId,
  };

  use super::{
    capture_window_ids, input_region_rects, strip_local_cursor,
  };
  use crate::{
    commands::container::attach_container,
    models::{
      Monitor, NonTilingWindow, RootContainer, TilingWindow,
      WindowContainer, Workspace,
    },
    stage_manager::{
      design_unit,
      intent::{self, StageIntent},
      layout::{Scroll, StripLayout},
      presenter::DrawOp,
      reserved_width, scaled,
      snapshot::{
        CardSnapshot, CardWindowSnapshot, LiveWindowSnapshot, MonitorStrip,
      },
      visuals::{
        CARD_HEIGHT, CLOSE_BUTTON_INSET, CLOSE_BUTTON_SIZE,
        STACK_STEP_RATIO, STAGE_HIGHLIGHT_WIDTH,
      },
      StageManager,
    },
    traits::{CommonGetters, PositionGetters, WindowGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// The polled cursor is in screen coordinates and has to be converted
  /// by the strip rect's origin. On a monitor that does not start at
  /// (0, 0) — e.g. the secondary monitor above the primary, at y = -1080 —
  /// the overlay window's input offset is (0, 0); using it made every
  /// press look like a drag far outside the strip, so clicks on that
  /// monitor's cards never switched the stage.
  #[test]
  fn polled_cursor_is_converted_by_the_strip_origin() {
    let secondary = Rect::from_xy(0, -1080, 235, 1080);
    assert_eq!(
      strip_local_cursor(&Point { x: 112, y: -611 }, &secondary),
      (112, 469),
      "a click on the first card of a two-card strip (slot y 392..546) \
       must land on that card, not 1080 px above the strip"
    );

    let primary = Rect::from_xy(0, 0, 235, 1038);
    assert_eq!(
      strip_local_cursor(&Point { x: 112, y: 116 }, &primary),
      (112, 116)
    );
  }

  /// Whether any of the rectangles contains the point.
  fn covers(rects: &[Rect], x: i32, y: i32) -> bool {
    rects
      .iter()
      .any(|rect| rect.contains_point(&Point { x, y }))
  }

  /// A card layer op with the given rectangle and scale, otherwise at
  /// rest.
  fn card_op(rect: Rect, scale: f32) -> DrawOp {
    DrawOp::Card {
      window_id: uuid::Uuid::new_v4(),
      rect,
      tilt_deg: 0.0,
      scale,
      opacity: 1.0,
      has_picture: true,
      blur: false,
      is_front: true,
    }
  }

  /// The input region is the union of everything a frame draws (cards
  /// scaled about their centre, app icons, close buttons) and the visible
  /// cards' hit rectangles, so nothing drawn is clipped by the region and
  /// every clickable card keeps receiving input.
  #[test]
  fn input_region_covers_drawn_bounds_and_hit_rects() {
    let hit = Rect::from_xy(24, 45, 176, 154);
    let ops = vec![
      card_op(Rect::from_xy(24, 63, 176, 112), 1.06),
      DrawOp::AppIcon {
        window_id: uuid::Uuid::new_v4(),
        rect: Rect::from_xy(16, 148, 38, 38),
        opacity: 1.0,
      },
      DrawOp::CloseButton {
        rect: Rect::from_xy(176, 67, 20, 20),
        opacity: 1.0,
      },
    ];

    let rects = input_region_rects(&ops, &[hit], (0, 0));

    assert!(
      covers(&rects, 100, 190),
      "the hit margin below the card is interactive even where nothing \
       is drawn"
    );
    assert!(
      covers(&rects, 20, 100),
      "a hovered card scaled 1.06 grows beyond its rest rect"
    );
    assert!(
      covers(&rects, 18, 160),
      "the app icon overhangs the card's left edge"
    );
    assert!(
      !covers(&rects, 100, 40),
      "blank strip area above the page is not part of the region"
    );
    assert!(
      !covers(&rects, 100, 300),
      "blank strip area below the page is not part of the region"
    );
  }

  /// The input region is translated from strip-local into window-local
  /// coordinates (the overlay window covers the working area while a
  /// window flies), and every rectangle is padded by one pixel so
  /// anti-aliased edges are never clipped.
  #[test]
  fn input_region_is_translated_and_padded() {
    let ops = vec![card_op(Rect::from_xy(24, 63, 176, 112), 1.0)];

    let rects = input_region_rects(&ops, &[], (1685, 0));

    assert!(covers(&rects, 1685 + 24, 100));
    assert!(
      covers(&rects, 1685 + 23, 63),
      "the region is padded by one pixel"
    );
    assert!(!covers(&rects, 1685 + 22, 63));
    assert!(
      !covers(&rects, 100, 100),
      "left of the enlarged window's strip-local origin is not covered"
    );
  }

  /// The stage highlight is ignored: it is only drawn while a card is
  /// dragged, and a drag keeps the whole window interactive instead.
  #[test]
  fn input_region_ignores_the_stage_highlight() {
    let ops = vec![DrawOp::StageHighlight {
      rect: Rect::from_xy(235, 1, 1683, 1028),
    }];

    assert_eq!(input_region_rects(&ops, &[], (0, 0)), Vec::<Rect>::new());
  }

  /// A frame with nothing drawn and no cards has no input region: the
  /// whole window passes clicks through until it is hidden.
  #[test]
  fn empty_frame_has_no_input_region() {
    assert_eq!(input_region_rects(&[], &[], (0, 0)), Vec::<Rect>::new());
  }

  /// Without borderless capture (consumer Windows 10), only live cards
  /// (windows that are both live windows and card windows) get a capture
  /// session; visible windows do not, so their sessions cannot draw the
  /// yellow capture border. With borderless capture every live window is
  /// captured.
  #[test]
  fn capture_plan_without_borderless_capture_only_captures_live_cards() {
    let visible = uuid::Uuid::new_v4();
    let live_card = uuid::Uuid::new_v4();
    let stowed_card = uuid::Uuid::new_v4();

    let strip = MonitorStrip {
      device_name: "\\\\.\\DISPLAY1".to_string(),
      bounds: Rect::from_xy(0, 0, 1920, 1080),
      working_area: Rect::from_xy(0, 0, 1920, 1040),
      scale_factor: 1.0,
      is_visible: true,
      cards: vec![CardSnapshot {
        app_keys: vec!["app".to_string()],
        stage_app_keys: vec!["app".to_string()],
        windows: vec![
          CardWindowSnapshot {
            window_id: live_card,
            native_window_id: WindowId(1),
            app_key: "app".to_string(),
          },
          CardWindowSnapshot {
            window_id: stowed_card,
            native_window_id: WindowId(2),
            app_key: "app".to_string(),
          },
        ],
      }],
      live_windows: vec![
        LiveWindowSnapshot {
          window_id: visible,
          native_window_id: WindowId(3),
        },
        LiveWindowSnapshot {
          window_id: live_card,
          native_window_id: WindowId(1),
        },
      ],
    };

    assert_eq!(
      capture_window_ids(&strip, false),
      HashSet::from([live_card]),
      "without borderless capture only the live card is captured"
    );
    assert_eq!(
      capture_window_ids(&strip, true),
      HashSet::from([visible, live_card]),
      "with borderless capture every live window is captured"
    );
  }

  /// Windows `CREATE_NO_WINDOW` process creation flag, so helper
  /// processes never pop up a console window.
  const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

    /// Handle of the third window (stays black; a visible window of the
    /// placeholder card's application).
    hwnd_c: isize,

    /// Handle of the fourth window (stays lime; hidden until the
    /// `show-d` trigger, then shown on the stage and restored from it).
    hwnd_d: isize,

    /// Handle of the fifth window (stays black; hidden until the
    /// `show-e` trigger, then a new window appearing on the stage).
    hwnd_e: isize,

    /// Physical bounds of the primary monitor.
    bounds: Rect,

    /// Physical working area of the primary monitor.
    working_area: Rect,

    /// DPI scale factor of the primary monitor.
    scale_factor: f32,
  }

  /// The helper process owning the test windows; stopped gracefully or
  /// killed on drop, so no helper outlives the test even when it fails.
  /// The scratch directory (including screenshots) is removed on drop.
  struct WindowHelper {
    /// Scratch directory holding the helper's `stop` file trigger.
    dir: PathBuf,

    /// The helper process, until it exited.
    child: Option<Child>,
  }

  /// Everything the smoke test phases operate on.
  ///
  /// Fields drop in declaration order: the WM state (and its tokio
  /// runtime context) before the helper, so a failing assertion never
  /// leaves the state redrawing windows whose handles are already gone.
  struct Fixture {
    /// Tokio runtime the flight phases run under: the WM's native calls
    /// (`set_z_order`, border effects) spawn tasks on it.
    _runtime: tokio::runtime::Runtime,

    /// Handle of the runtime, entered by the phases that call the WM's
    /// sync (`platform_sync`), which spawns tasks on the runtime.
    runtime_handle: tokio::runtime::Handle,

    /// WM state holding the mock tree and the stage manager under test.
    state: WmState,

    /// User config of the flight phases (stage manager enabled, default
    /// everything else).
    user_config: UserConfig,

    /// Helper process owning the test windows.
    helper: WindowHelper,

    /// Test windows and monitor metrics.
    windows: TestWindows,

    /// Stage manager config the strips were started with.
    config: StageManagerConfig,

    /// Mock container tree.
    root: RootContainer,

    /// The displayed workspace, unaffected by the strip reservation.
    displayed: Workspace,

    /// Container of the first test window.
    window_a: TilingWindow,

    /// Container of the second test window.
    window_b: TilingWindow,

    /// Container of the placeholder window (minimized from the start,
    /// never live, own application).
    window_c: TilingWindow,

    /// Container of the visible window of the placeholder card's
    /// application.
    window_d: TilingWindow,

    /// Screen rect of the strip.
    strip_rect: Rect,

    /// Handle of the strip's overlay window, raised before every
    /// simulated interaction (see [`raise_strip_over`]).
    strip_hwnd: isize,

    /// Strip-local front card rect of the first (PowerShell) card.
    card_rect: Rect,

    /// Strip-local front card rect of the placeholder card, in the
    /// two-card page.
    placeholder_card_rect: Rect,

    /// Strip-local front card rect of the single card shown once both
    /// cards are grouped, on the one-card page.
    group_card_rect: Rect,

    /// Intents reported by the strip.
    intent_rx: UnboundedReceiver<StageIntent>,
  }

  impl Fixture {
    /// Syncs the stage manager with the current mock tree.
    fn sync(&mut self) {
      self
        .state
        .stage_manager
        .sync(&self.state.root_container, &self.config);
    }
  }

  /// Creates three small, non-activating `WinForms` windows (red, blue,
  /// and black) parked next to the strip, cycling the first window's color
  /// to green while a `toggle` file exists and the second window's color
  /// to green while a `toggle-b` file exists, until a `stop` file is
  /// written.
  const WINDOWS_SCRIPT: &str = r#"param([string]$dir)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$src = @"
using System;
using System.Runtime.InteropServices;
using System.Windows.Forms;
public class NoActivateForm : Form {
  protected override bool ShowWithoutActivation { get { return true; } }
  [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")]
  static extern IntPtr GetWindowLongPtr(IntPtr hWnd, int nIndex);
  [DllImport("user32.dll", EntryPoint = "SetWindowLongPtrW")]
  static extern IntPtr SetWindowLongPtr(IntPtr hWnd, int nIndex, IntPtr dwNewLong);
  public void SetNoActivate(bool on) {
    long exStyle = GetWindowLongPtr(Handle, -20).ToInt64();
    exStyle = on ? (exStyle | 0x08000000L) : (exStyle & ~0x08000000L);
    SetWindowLongPtr(Handle, -20, new IntPtr(exStyle));
  }
}
public static class Native {
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
"@
Add-Type -TypeDefinition $src -ReferencedAssemblies System.Windows.Forms
[void][Native]::SetProcessDpiAwarenessContext([IntPtr](-4))
function New-Form($title, $color, $x, $y, $border) {
  $f = New-Object NoActivateForm
  $f.Text = $title
  $f.BackColor = $color
  $f.StartPosition = 'Manual'
  $f.FormBorderStyle = $border
  $f.ClientSize = New-Object System.Drawing.Size(160, 100)
  $f.Location = New-Object System.Drawing.Point($x, $y)
  # `WS_EX_NOACTIVATE` keeps `Show()` from taking the foreground. It is
  # removed after showing because Windows Graphics Capture rejects
  # windows with that style.
  $f.SetNoActivate($true)
  $f.Show()
  return $f
}
$fgBefore = [Native]::GetForegroundWindow()
$a = New-Form 'stage-smoke-A' ([System.Drawing.Color]::Red) 260 120 'FixedSingle'
$b = New-Form 'stage-smoke-B' ([System.Drawing.Color]::Blue) 260 300 'FixedSingle'
$c = New-Form 'stage-smoke-C' ([System.Drawing.Color]::Black) 260 480 'FixedSingle'
# Windows D and E start hidden; `show-d` / `show-e` files show them. E is
# resizable, so the WM manages it as a tiling window.
$d = New-Form 'stage-smoke-D' ([System.Drawing.Color]::Lime) 260 640 'FixedSingle'
$e = New-Form 'stage-smoke-E' ([System.Drawing.Color]::Black) 260 800 'Sizable'
$d.Hide()
$e.Hide()
[System.Windows.Forms.Application]::DoEvents()
$a.SetNoActivate($false)
$b.SetNoActivate($false)
$c.SetNoActivate($false)
$d.SetNoActivate($false)
$e.SetNoActivate($false)
[System.Windows.Forms.Application]::DoEvents()
$fgAfter = [Native]::GetForegroundWindow()
$wa = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
$bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$dpi = [Native]::GetDpiForWindow($a.Handle)
"HWND_A=$($a.Handle) HWND_B=$($b.Handle) HWND_C=$($c.Handle) HWND_D=$($d.Handle) HWND_E=$($e.Handle) WA=$($wa.X),$($wa.Y),$($wa.Width),$($wa.Height) BOUNDS=$($bounds.X),$($bounds.Y),$($bounds.Width),$($bounds.Height) DPI=$dpi FG=$fgAfter FG_SAME=$($fgBefore -eq $fgAfter) FG_OURS=$($fgAfter.ToInt64() -eq $a.Handle.ToInt64() -or $fgAfter.ToInt64() -eq $b.Handle.ToInt64() -or $fgAfter.ToInt64() -eq $c.Handle.ToInt64() -or $fgAfter.ToInt64() -eq $d.Handle.ToInt64() -or $fgAfter.ToInt64() -eq $e.Handle.ToInt64())" | Out-File -Encoding ascii "$dir\windows.txt"
while (-not (Test-Path "$dir\stop")) {
  if (Test-Path "$dir\toggle") { $a.BackColor = [System.Drawing.Color]::Lime } else { $a.BackColor = [System.Drawing.Color]::Red }
  if (Test-Path "$dir\toggle-b") { $b.BackColor = [System.Drawing.Color]::Lime } else { $b.BackColor = [System.Drawing.Color]::Blue }
  if (Test-Path "$dir\show-d") { $d.Show() }
  if (Test-Path "$dir\show-e") { $e.Show() }
  [System.Windows.Forms.Application]::DoEvents()
  Start-Sleep -Milliseconds 40
}
$a.Close()
$b.Close()
$c.Close()
$d.Close()
$e.Close()
"#;

  /// Waits up to a timeout for the strip window (class
  /// `GlazeWMStageStrip`) of the given process to be visible, hidden, or
  /// gone, and reports its state, its rect, and the current foreground
  /// window.
  const PROBE_SCRIPT: &str = r#"param([int]$targetPid, [int]$timeoutSec, [int]$wantVisible)
$src = @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class Probe {
  public delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lparam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hwnd, StringBuilder sb, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT r);
  [DllImport("user32.dll")] public static extern int GetWindowRgnBox(IntPtr hwnd, out RECT r);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  public static uint ForegroundPid() {
    uint pid;
    GetWindowThreadProcessId(GetForegroundWindow(), out pid);
    return pid;
  }
  public static string RectStr(IntPtr hwnd) {
    RECT r;
    GetWindowRect(hwnd, out r);
    return r.Left + "," + r.Top + "," + (r.Right - r.Left) + "," + (r.Bottom - r.Top);
  }
  public static string RegionStr(IntPtr hwnd) {
    RECT r;
    int type = GetWindowRgnBox(hwnd, out r);
    if (type == 0) return "none";
    if (type == 1) return "empty";
    return r.Left + "," + r.Top + "," + (r.Right - r.Left) + "," + (r.Bottom - r.Top);
  }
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
      "OK HWND=$h VISIBLE=$visible RECT=$([Probe]::RectStr($h)) REGION=$([Probe]::RegionStr($h)) FG=$([Probe]::GetForegroundWindow()) FG_OURS=$([Probe]::ForegroundPid() -eq [uint32]$targetPid)"
      exit 0
    }
  }
  if ($wantVisible -eq 2 -and $h -eq [IntPtr]::Zero) { "OK HWND=0 GONE FG=$([Probe]::GetForegroundWindow()) FG_OURS=$([Probe]::ForegroundPid() -eq [uint32]$targetPid)"; exit 0 }
  Start-Sleep -Milliseconds 50
}
$h = [Probe]::Find([uint32]$targetPid)
if ($h -eq [IntPtr]::Zero) { "TIMEOUT HWND=0 FG=$([Probe]::GetForegroundWindow())" } else { "TIMEOUT HWND=$h VISIBLE=$([Probe]::IsWindowVisible($h)) RECT=$([Probe]::RectStr($h)) FG=$([Probe]::GetForegroundWindow())" }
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
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
  public static uint ForegroundPid() {
    uint pid;
    GetWindowThreadProcessId(GetForegroundWindow(), out pid);
    return pid;
  }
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
"OK FG_BEFORE=$fgBefore FG_AFTER=$([Input]::GetForegroundWindow()) FG_PID=$([Input]::ForegroundPid()) FG_SAME=$($fgBefore -eq [Input]::GetForegroundWindow())"
"#;

  /// Presses the left button at one point, moves the cursor in ten steps
  /// to another point, and releases it; restores the cursor afterwards.
  ///
  /// Each step waits long enough for the strip's drag poll (paced by the
  /// vblank) to see the cursor move.
  const DRAG_SCRIPT: &str = r#"param([int]$x1, [int]$y1, [int]$x2, [int]$y2)
$src = @"
using System;
using System.Runtime.InteropServices;
public static class Input {
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
}
"@
Add-Type -TypeDefinition $src
[void][Input]::SetProcessDpiAwarenessContext([IntPtr](-4))
$orig = New-Object Input+POINT
[void][Input]::GetCursorPos([ref]$orig)
[void][Input]::SetCursorPos($x1, $y1)
Start-Sleep -Milliseconds 250
[Input]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 100
for ($i = 1; $i -le 10; $i++) {
  $x = [int]($x1 + ($x2 - $x1) * $i / 10)
  $y = [int]($y1 + ($y2 - $y1) * $i / 10)
  [void][Input]::SetCursorPos($x, $y)
  Start-Sleep -Milliseconds 60
}
Start-Sleep -Milliseconds 250
[Input]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 150
[void][Input]::SetCursorPos($orig.X, $orig.Y)
"OK"
"#;

  /// Presses the left button at one point, moves the cursor in ten steps
  /// to another point, and holds the button there until a `release` file
  /// appears in `dir` (at most 15 s); writes a `drag_ready` file once the
  /// cursor arrived. Releases the button and restores the cursor
  /// afterwards.
  const DRAG_HOLD_SCRIPT: &str = r#"param([int]$x1, [int]$y1, [int]$x2, [int]$y2, [string]$dir)
$src = @"
using System;
using System.Runtime.InteropServices;
public static class Input {
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
}
"@
Add-Type -TypeDefinition $src
[void][Input]::SetProcessDpiAwarenessContext([IntPtr](-4))
$orig = New-Object Input+POINT
[void][Input]::GetCursorPos([ref]$orig)
[void][Input]::SetCursorPos($x1, $y1)
Start-Sleep -Milliseconds 250
[Input]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 100
for ($i = 1; $i -le 10; $i++) {
  $x = [int]($x1 + ($x2 - $x1) * $i / 10)
  $y = [int]($y1 + ($y2 - $y1) * $i / 10)
  [void][Input]::SetCursorPos($x, $y)
  Start-Sleep -Milliseconds 60
}
Start-Sleep -Milliseconds 200
Set-Content -Path "$dir\drag_ready" -Value "ready"
$sw = [Diagnostics.Stopwatch]::StartNew()
while (-not (Test-Path "$dir\release") -and $sw.Elapsed.TotalSeconds -lt 15) { Start-Sleep -Milliseconds 25 }
[Input]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 150
[void][Input]::SetCursorPos($orig.X, $orig.Y)
"OK"
"#;

  /// Right-clicks a point, waits for the native popup menu of the strip
  /// process (a visible `#32768` window) to appear, saves a screenshot of
  /// a region while the menu is open, dismisses the menu (`esc` presses
  /// Escape, `item` left-clicks the item at the given offset from the
  /// click point), saves a second screenshot of the same region once the
  /// menu is gone, and restores the cursor.
  ///
  /// Reports `MENU_OPEN`, `MENU_CLOSED`, and whether the foreground window
  /// did not change (`FG_SAME`) across the menu.
  const MENU_SCRIPT: &str = r##"param([uint32]$targetPid, [int]$x, [int]$y, [string]$action, [int]$itemX, [int]$itemY, [string]$out, [string]$out2, [int]$sx, [int]$sy, [int]$w, [int]$h)
Add-Type -AssemblyName System.Drawing
$src = @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class Menu {
  public delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lparam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hwnd, StringBuilder sb, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr ctx);
  // A native popup menu is a visible window of class '#32768' owned by the
  // process that tracks it.
  public static bool MenuOpen(uint pid) {
    bool found = false;
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      if (p == pid && IsWindowVisible(h)) {
        var cls = new StringBuilder(16); GetClassName(h, cls, 16);
        if (cls.ToString() == "#32768") { found = true; return false; }
      }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
"@
Add-Type -TypeDefinition $src
[void][Menu]::SetProcessDpiAwarenessContext([IntPtr](-4))
function Save-Shot($path) {
  $bmp = New-Object System.Drawing.Bitmap $w, $h
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($sx, $sy, 0, 0, (New-Object System.Drawing.Size $w, $h))
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose()
  $bmp.Dispose()
}
$orig = New-Object Menu+POINT
[void][Menu]::GetCursorPos([ref]$orig)
$fgBefore = [Menu]::GetForegroundWindow()
[void][Menu]::SetCursorPos($x, $y)
Start-Sleep -Milliseconds 250
[Menu]::mouse_event(0x0008, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 60
[Menu]::mouse_event(0x0010, 0, 0, 0, [UIntPtr]::Zero)
$sw = [Diagnostics.Stopwatch]::StartNew()
while (-not [Menu]::MenuOpen($targetPid) -and $sw.ElapsedMilliseconds -lt 3000) { Start-Sleep -Milliseconds 30 }
$open = [Menu]::MenuOpen($targetPid)
if ($open -and $out -ne "none") { Start-Sleep -Milliseconds 200; Save-Shot $out }
if ($open) {
  if ($action -eq "esc") {
    [Menu]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero)
    [Menu]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero)
  } else {
    [void][Menu]::SetCursorPos($x + $itemX, $y + $itemY)
    Start-Sleep -Milliseconds 200
    [Menu]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 60
    [Menu]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
  }
}
$sw.Restart()
while ([Menu]::MenuOpen($targetPid) -and $sw.ElapsedMilliseconds -lt 3000) { Start-Sleep -Milliseconds 30 }
$closed = -not [Menu]::MenuOpen($targetPid)
# Best-effort cleanup so a failed run does not leave a menu open.
if (-not $closed) {
  [Menu]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero)
  [Menu]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 300
}
Start-Sleep -Milliseconds 250
if ($out2 -ne "none") { Save-Shot $out2 }
$fgAfter = [Menu]::GetForegroundWindow()
[void][Menu]::SetCursorPos($orig.X, $orig.Y)
"OK FG_BEFORE=$fgBefore FG_AFTER=$fgAfter FG_SAME=$($fgBefore -eq $fgAfter) MENU_OPEN=$([int]$open) MENU_CLOSED=$([int]$closed)"
"##;

  /// Waits for a `go` file, then captures a window flight of the strip of
  /// the given process while it happens: a screenshot of a screen region
  /// right at the start of the flight and one after it, and the strip
  /// overlay window's rectangle sampled every few milliseconds for 450 ms
  /// (the widest rectangle seen and the final one).
  ///
  /// Writes `flight.txt` (`MAX_W`, `MAX_H`, `FINAL`, `MID_MS`) and creates
  /// `flight_done`. With a region width of 0 the screenshots are skipped.
  const FLIGHT_SCRIPT: &str = r#"param([uint32]$targetPid, [string]$dir, [string]$outMid, [string]$outAfter, [int]$x, [int]$y, [int]$w, [int]$h)
Add-Type -AssemblyName System.Drawing
$src = @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class FlightProbe {
  public delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lparam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hwnd, StringBuilder sb, int n);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT r);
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
  public static string RectStr(IntPtr hwnd) {
    RECT r;
    GetWindowRect(hwnd, out r);
    return r.Left + "," + r.Top + "," + (r.Right - r.Left) + "," + (r.Bottom - r.Top);
  }
}
"@
Add-Type -TypeDefinition $src
function Save-Shot($path) {
  if ($w -le 0) { return }
  $bmp = New-Object System.Drawing.Bitmap $w, $h
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size $w, $h))
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose()
  $bmp.Dispose()
}
Set-Content -Path "$dir\flight_ready" -Value "ready"
while (-not (Test-Path "$dir\go")) { Start-Sleep -Milliseconds 5 }
$sw = [Diagnostics.Stopwatch]::StartNew()
Save-Shot $outMid
$midMs = $sw.ElapsedMilliseconds
$hwnd = [FlightProbe]::Find($targetPid)
$maxW = 0
$maxH = 0
$final = ""
while ($sw.ElapsedMilliseconds -lt 450 -and $hwnd -ne [IntPtr]::Zero) {
  $rect = [FlightProbe]::RectStr($hwnd)
  $parts = $rect.Split(',')
  if ([int]$parts[2] -gt $maxW) { $maxW = [int]$parts[2] }
  if ([int]$parts[3] -gt $maxH) { $maxH = [int]$parts[3] }
  $final = $rect
  Start-Sleep -Milliseconds 4
}
Save-Shot $outAfter
"MAX_W=$maxW MAX_H=$maxH FINAL=$final MID_MS=$midMs" | Out-File -Encoding ascii "$dir\flight.txt"
Set-Content -Path "$dir\flight_done" -Value "done"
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
      ("drag.ps1", DRAG_SCRIPT),
      ("drag_hold.ps1", DRAG_HOLD_SCRIPT),
      ("menu.ps1", MENU_SCRIPT),
      ("flight.ps1", FLIGHT_SCRIPT),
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
        value_of(&report, "FG_OURS"),
        "False",
        "showing the test windows must not take the foreground window"
      );

      let windows = TestWindows {
        hwnd_a: hwnd("HWND_A"),
        hwnd_b: hwnd("HWND_B"),
        hwnd_c: hwnd("HWND_C"),
        hwnd_d: hwnd("HWND_D"),
        hwnd_e: hwnd("HWND_E"),
        bounds: parse_rect(value_of(&report, "BOUNDS")),
        working_area: parse_rect(value_of(&report, "WA")),
        scale_factor: value_of(&report, "DPI").parse::<f32>().unwrap()
          / 96.0,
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

      let _ = fs::remove_dir_all(&self.dir);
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

  /// Current screen rect of the visible strip window, as reported by the
  /// probe.
  fn probe_rect(dir: &Path) -> Rect {
    let output = probe(dir, Some(true));
    parse_rect(value_of(&output, "RECT"))
  }

  /// Bounding box of the visible strip window's input region (in
  /// window-local coordinates), or `None` while the window has no region
  /// (the whole window rectangle is interactive).
  fn probe_region(dir: &Path) -> Option<Rect> {
    let output = probe(dir, Some(true));

    match value_of(&output, "REGION") {
      "none" | "empty" => None,
      values => Some(parse_rect(values)),
    }
  }

  /// A drag whose helper process keeps the left button down until
  /// [`HeldDrag::release`], so the test can inspect the screen while the
  /// card is being dragged.
  struct HeldDrag {
    /// The helper process, until it exited or was killed.
    child: Option<Child>,

    /// Scratch directory holding the helper's trigger files.
    dir: PathBuf,
  }

  impl HeldDrag {
    /// Starts the helper and waits until the cursor reached `to` with the
    /// button still down.
    fn start(
      dir: &Path,
      strip_hwnd: isize,
      from: &Point,
      to: &Point,
    ) -> Self {
      raise_strip_over(strip_hwnd, from);
      let _ = fs::remove_file(dir.join("release"));
      let _ = fs::remove_file(dir.join("drag_ready"));

      let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(dir.join("drag_hold.ps1"))
        .args([
          from.x.to_string(),
          from.y.to_string(),
          to.x.to_string(),
          to.y.to_string(),
          dir.to_string_lossy().to_string(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

      let held = Self {
        child: Some(child),
        dir: dir.to_path_buf(),
      };

      wait_until("the held drag to reach its destination", || {
        dir.join("drag_ready").exists()
      });

      held
    }

    /// Releases the button and waits for the helper to exit.
    fn release(mut self) {
      let _ = fs::write(self.dir.join("release"), b"");

      let Some(mut child) = self.child.take() else {
        return;
      };

      wait_until("the held drag helper to exit", || {
        child.try_wait().unwrap().is_some()
      });
    }
  }

  impl Drop for HeldDrag {
    fn drop(&mut self) {
      // End the drag first so a panicking assertion never leaves the left
      // mouse button down; only kill a helper that does not react.
      let _ = fs::write(self.dir.join("release"), b"");

      if let Some(mut child) = self.child.take() {
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
          if child.try_wait().unwrap().is_some() {
            return;
          }

          thread::sleep(Duration::from_millis(25));
        }

        let _ = child.kill();
        let _ = child.wait();
      }
    }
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

    load_shot(dir, "shot.png")
  }

  /// Loads a screenshot saved by a helper script.
  fn load_shot(dir: &Path, name: &str) -> RgbImage {
    image::load_from_memory(&fs::read(dir.join(name)).unwrap())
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

  /// Fraction of pixels of a color in the center of a card's slot rect
  /// (the card is tilted, so only its center is sampled). The slot rect
  /// is physically scaled already; its width is the card width and its
  /// height includes the hit margin below the card.
  fn color_fraction(shot: &RgbImage, card: &Rect, color: Color) -> f64 {
    let card_width = card.width();
    let card_height = card_width * 112 / 176;

    let left = card.x() + card_width * 3 / 10;
    let top = card.y() + card_height * 3 / 10;
    let right = card.x() + card_width * 7 / 10;
    let bottom = card.y() + card_height * 7 / 10;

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

  /// Mean brightness (average of the RGB channels) of a screenshot region.
  // LINT: Screenshot regions are tiny, so the sums fit `f64` exactly.
  #[allow(clippy::cast_precision_loss)]
  fn mean_brightness(shot: &RgbImage, rect: &Rect) -> f64 {
    let mut total = 0_u64;
    let mut count = 0_u64;

    for y in rect.y()..rect.bottom {
      for x in rect.x()..rect.right {
        let [r, g, b] = shot
          .get_pixel(u32::try_from(x).unwrap(), u32::try_from(y).unwrap())
          .0;

        total += u64::from(r) + u64::from(g) + u64::from(b);
        count += 3;
      }
    }

    total as f64 / count as f64
  }

  /// Vertical extent (`top`, `bottom`) of the dark card surface in column
  /// `x` within `y0..y1`, or `None` when the column has no dark pixel.
  fn dark_column(
    shot: &RgbImage,
    x: i32,
    y0: i32,
    y1: i32,
  ) -> Option<(i32, i32)> {
    let is_dark = |y: i32| {
      let [r, g, b] = shot
        .get_pixel(u32::try_from(x).unwrap(), u32::try_from(y).unwrap())
        .0;

      r < 90 && g < 90 && b < 100
    };

    let top = (y0..y1).find(|y| is_dark(*y))?;
    let bottom = (top..y1).rev().find(|y| is_dark(*y))?;

    Some((top, bottom))
  }

  /// Brings the test's strip window back to the top of the topmost band.
  ///
  /// The strip is `WS_EX_TOPMOST`. Another topmost strip — the window
  /// manager running on this machine, when it has the Stage Manager on —
  /// docks at the same edge and rises above the test's strip whenever it
  /// redraws a flight or a drag, and would then take the test's clicks.
  fn raise_strip(hwnd: isize) {
    use wm_platform::{
      NativeWindowWindowsExt, WindowZOrder, SWP_NOACTIVATE,
      SWP_NOCOPYBITS, SWP_NOSENDCHANGING,
    };

    let strip = NativeWindow::from_handle(hwnd);
    strip
      .set_window_pos(
        // `HWND_TOP` brings a topmost window to the top of the topmost
        // band; `HWND_TOPMOST` only re-asserts the band itself.
        &WindowZOrder::Top,
        &strip.frame().unwrap(),
        SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOSENDCHANGING,
      )
      .unwrap();
  }

  /// Brings the test's strip window above every other topmost window and
  /// waits until it is the window under `point`, so a simulated click or
  /// drag there reaches this strip and not another one (see
  /// [`raise_strip`]). The window manager running on the machine, if it
  /// has the Stage Manager on, docks its own topmost strip at the same
  /// edge and rises above the test's strip whenever it shows again. A
  /// window manager built with the `ui_access` feature keeps its strip in
  /// the `UIAccess` band, which no window of a normal process can rise
  /// above: the smoke test has to be built with `--features ui_access`
  /// as well on such a machine.
  fn raise_strip_over(hwnd: isize, point: &Point) {
    let dispatcher = Dispatcher::mock();

    wait_until(
      "the test's strip to be the topmost window at the point",
      || {
        raise_strip(hwnd);

        dispatcher
          .window_from_point(point)
          .ok()
          .flatten()
          .is_some_and(|window| window.hwnd().0 == hwnd)
      },
    );
  }

  /// Simulates a hover and click at a screen point; returns whether the
  /// foreground window did not become the strip's process.
  fn click(dir: &Path, strip_hwnd: isize, point: &Point) -> bool {
    raise_strip_over(strip_hwnd, point);

    let output = run_script(
      dir,
      "click.ps1",
      &[&point.x.to_string(), &point.y.to_string()],
    );

    assert!(output.starts_with("OK"), "{output}");
    println!("click at {point:?}: {}", output.trim());

    value_of(&output, "FG_PID").parse::<u32>().unwrap()
      != std::process::id()
  }

  /// Simulates a drag with the left button from one screen point to
  /// another (press, move in steps, release).
  fn drag(dir: &Path, strip_hwnd: isize, from: &Point, to: &Point) {
    raise_strip_over(strip_hwnd, from);

    let output = run_script(
      dir,
      "drag.ps1",
      &[
        &from.x.to_string(),
        &from.y.to_string(),
        &to.x.to_string(),
        &to.y.to_string(),
      ],
    );

    assert!(output.starts_with("OK"), "{output}");
    println!("drag from {from:?} to {to:?}");
  }

  /// Right-clicks a screen point to open the strip's context menu, then
  /// dismisses it again with `action` (`"esc"` presses Escape; `"item"`
  /// left-clicks the menu item at `item_offset` from the click point).
  ///
  /// Returns the helper's report (`MENU_OPEN`, `MENU_CLOSED`, `FG_SAME`).
  /// When `shot` is given, a screenshot of that region is saved while the
  /// menu is open (`context-menu.png`) and once it closed
  /// (`context-menu-closed.png`).
  fn menu(
    dir: &Path,
    strip_hwnd: isize,
    point: &Point,
    action: &str,
    item_offset: (i32, i32),
    shot: Option<&Rect>,
  ) -> String {
    raise_strip_over(strip_hwnd, point);

    let (out, out2, sx, sy, w, h) = match shot {
      Some(rect) => (
        dir.join("context-menu.png").to_string_lossy().to_string(),
        dir
          .join("context-menu-closed.png")
          .to_string_lossy()
          .to_string(),
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
      ),
      // A bare `-` would be parsed as a parameter name by PowerShell.
      None => ("none".to_string(), "none".to_string(), 0, 0, 0, 0),
    };

    let output = run_script(
      dir,
      "menu.ps1",
      &[
        &std::process::id().to_string(),
        &point.x.to_string(),
        &point.y.to_string(),
        action,
        &item_offset.0.to_string(),
        &item_offset.1.to_string(),
        &out,
        &out2,
        &sx.to_string(),
        &sy.to_string(),
        &w.to_string(),
        &h.to_string(),
      ],
    );

    assert!(output.starts_with("OK"), "{output}");
    println!("context menu ({action}) at {point:?}: {}", output.trim());

    output
  }

  /// Offset from the context menu's click point to the center of its
  /// item `index` (1 = first item): the menu opens with its top-left
  /// corner at the click point, and each item is about 22 logical px
  /// tall.
  #[allow(clippy::cast_precision_loss)] // Small item indexes.
  fn menu_item_offset(fixture: &Fixture, index: i32) -> (i32, i32) {
    let scale = fixture.windows.scale_factor;

    (
      scaled(40.0, scale),
      scaled(10.0 + 22.0 * (index - 1) as f32, scale),
    )
  }

  /// Sample region of a placeholder card that is clear of its rounded
  /// corners, centered icon and corner app icon, for brightness checks.
  fn placeholder_sample(card: &Rect) -> Rect {
    let card_height = card.width() * 112 / 176;

    Rect::from_xy(
      card.x() + card.width() * 5 / 100,
      card.y() + card_height * 30 / 100,
      card.width() * 20 / 100,
      card_height * 40 / 100,
    )
  }

  /// Fraction of pixels of `rect` whose color differs between two
  /// screenshots of the same region by more than 12 in any channel.
  fn differing_fraction(a: &RgbImage, b: &RgbImage, rect: &Rect) -> f64 {
    let mut differing = 0_u32;
    let mut total = 0_u32;

    for y in rect.y()..rect.bottom {
      for x in rect.x()..rect.right {
        let x = u32::try_from(x).unwrap();
        let y = u32::try_from(y).unwrap();
        let pa = a.get_pixel(x, y).0;
        let pb = b.get_pixel(x, y).0;

        total += 1;

        if pa.iter().zip(pb.iter()).any(|(channel_a, channel_b)| {
          channel_a.abs_diff(*channel_b) > 12
        }) {
          differing += 1;
        }
      }
    }

    f64::from(differing) / f64::from(total)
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

  /// Builds the mock tree: a monitor with a displayed workspace holding
  /// the two test windows as live windows of the PowerShell application,
  /// a third window that starts minimized and is never live (its own
  /// application, so it is a card of its own that always draws a
  /// placeholder), and a fourth, visible window of that same
  /// placeholder application (so adding the PowerShell card to the stage
  /// has a visible application to group it with).
  ///
  /// The third window reuses window B's native handle, so its centered
  /// app icon resolves to a real icon (handles are only read for icons of
  /// card windows).
  fn tree(
    windows: &TestWindows,
    window_a: &NativeWindow,
    window_b: &NativeWindow,
    window_c: &NativeWindow,
  ) -> (
    RootContainer,
    Workspace,
    TilingWindow,
    TilingWindow,
    TilingWindow,
    TilingWindow,
  ) {
    let container_a = TilingWindow::mock()
      .title("smoke-a".to_string())
      .process_name("powershell".to_string())
      .native(window_a.clone())
      .call();
    let container_b = TilingWindow::mock()
      .title("smoke-b".to_string())
      .process_name("powershell".to_string())
      .native(window_b.clone())
      .call();
    let container_c = TilingWindow::mock()
      .title("smoke-c".to_string())
      .process_name("placeholder-app".to_string())
      .native(window_b.clone())
      .call();
    container_c.set_state(WindowState::Minimized);
    let container_d = TilingWindow::mock()
      .title("smoke-d".to_string())
      .process_name("placeholder-app".to_string())
      .native(window_c.clone())
      .call();

    let displayed = Workspace::mock()
      .name("1".to_string())
      .tiling_containers(vec![
        container_a.clone().into(),
        container_b.clone().into(),
        container_c.clone().into(),
        container_d.clone().into(),
      ])
      .call();

    let monitor = Monitor::mock()
      .device_name("DISPLAY1".to_string())
      .bounds(windows.bounds.clone())
      .working_area(windows.working_area.clone())
      .scale_factor(windows.scale_factor)
      .workspaces(vec![displayed.clone()])
      .call();

    let root = RootContainer::new();
    attach_container(&monitor.clone().into(), &root.clone().into(), None)
      .unwrap();

    (
      root,
      displayed,
      container_a,
      container_b,
      container_c,
      container_d,
    )
  }

  /// Physical height of a card and of a slot box, in pixels, at the given
  /// design unit.
  #[allow(clippy::cast_precision_loss)]
  fn card_metrics(unit: f32) -> (i32, i32) {
    let card_height = scaled(CARD_HEIGHT as f32, unit);
    let slot_box =
      scaled(CARD_HEIGHT as f32 * (1.0 + 2.0 * STACK_STEP_RATIO), unit);

    (card_height, slot_box)
  }

  /// Strip-local front card rects the smoke test phases expect: the first
  /// (placeholder) and second (PowerShell) card of the two-card page, and
  /// the single card of the one-card page.
  ///
  /// The front card sits at the bottom of the slot box (which holds the
  /// three-layer stack).
  fn expected_card_rects(
    stage_config: &StageManagerConfig,
    working_area: &Rect,
    scale_factor: f32,
  ) -> (Rect, Rect, Rect) {
    let layout = StripLayout::new(
      stage_config,
      scale_factor,
      working_area.height(),
      2,
      Scroll::start(),
    );
    let group_layout = StripLayout::new(
      stage_config,
      scale_factor,
      working_area.height(),
      1,
      Scroll::start(),
    );

    let unit = design_unit(stage_config, scale_factor);
    let (card_height, slot_box) = card_metrics(unit);
    let front_card_rect = |slot: &Rect| {
      Rect::from_xy(
        slot.x(),
        slot.y() + slot_box - card_height,
        slot.width(),
        card_height,
      )
    };

    (
      front_card_rect(&layout.cards[0].rect),
      front_card_rect(&layout.cards[1].rect),
      front_card_rect(&group_layout.cards[0].rect),
    )
  }

  /// Starts the helper, builds the mock tree (the two PowerShell test
  /// windows, the placeholder window minimized from the start, and the
  /// visible window of the placeholder's application), and starts the
  /// strips; verifies the reservation and that the strip window appeared
  /// without taking the foreground.
  fn start_fixture() -> Fixture {
    let dir = prepare_dir();
    let (helper, windows) = WindowHelper::spawn(&dir);

    let window_a = NativeWindow::from_handle(windows.hwnd_a);
    let window_b = NativeWindow::from_handle(windows.hwnd_b);
    let window_c = NativeWindow::from_handle(windows.hwnd_c);

    let stage_config = StageManagerConfig {
      enabled: true,
      ..StageManagerConfig::default()
    };
    let config = ParsedConfig {
      stage_manager: stage_config.clone(),
      ..ParsedConfig::default()
    };

    let (
      root,
      displayed,
      container_a,
      container_b,
      container_c,
      container_d,
    ) = tree(&windows, &window_a, &window_b, &window_c);
    let working_area = windows.working_area.clone();
    let strip_width = reserved_width(&stage_config, windows.scale_factor);

    let mut stage_manager = StageManager::new();
    let intent_rx = stage_manager.take_intent_rx().unwrap();

    stage_manager.apply_config(&config);
    stage_manager.sync(&root, &stage_config);

    // The flight phases drive the real WM state: the mock tree in a
    // `WmState` whose stage manager is the one under test, and a user
    // config that enables the stage manager.
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = WmState::new(Dispatcher::mock(), event_tx, exit_tx);
    state.root_container = root.clone();
    state.stage_manager = stage_manager;

    let config_path = dir.join("config.yaml");
    fs::write(&config_path, "stage_manager:\n  enabled: true\n").unwrap();
    let user_config = UserConfig::new(Some(config_path)).unwrap();

    // The WM's native calls (z-order, border effects) spawn tasks on a
    // tokio runtime.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let runtime_handle = runtime.handle().clone();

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
    // window, even before any window is minimized.
    let probe_output = probe(&dir, Some(true));
    println!("strip visible: {}", probe_output.trim());
    assert_eq!(value_of(&probe_output, "FG_OURS"), "False");
    let strip_hwnd: isize =
      value_of(&probe_output, "HWND").parse().unwrap();

    // The placeholder card (window C, minimized from the start) has the
    // first slot; the PowerShell card is appended when its windows are
    // minimized, so it gets the second one.
    let (placeholder_card_rect, card_rect, group_card_rect) =
      expected_card_rects(
        &stage_config,
        &working_area,
        windows.scale_factor,
      );

    Fixture {
      _runtime: runtime,
      runtime_handle,
      state,
      user_config,
      helper,
      windows,
      config: stage_config,
      root,
      displayed,
      window_a: container_a,
      window_b: container_b,
      window_c: container_c,
      window_d: container_d,
      strip_rect: Rect::from_xy(
        working_area.left,
        working_area.top,
        strip_width,
        working_area.height(),
      ),
      strip_hwnd,
      card_rect,
      placeholder_card_rect,
      group_card_rect,
      intent_rx,
    }
  }

  /// Screen point at the center of the given strip-local card body.
  fn card_body_point(fixture: &Fixture, card: &Rect) -> Point {
    let working_area = &fixture.windows.working_area;

    Point {
      x: working_area.left + card.x() + card.width() / 2,
      y: working_area.top + card.y() + card.height() / 2,
    }
  }

  /// Screen point at the center of the card's close button.
  fn card_close_point(fixture: &Fixture) -> Point {
    let working_area = &fixture.windows.working_area;
    let unit = design_unit(&fixture.config, fixture.windows.scale_factor);
    let size = scaled(CLOSE_BUTTON_SIZE, unit);
    let inset = scaled(CLOSE_BUTTON_INSET, unit);
    let card_right = fixture.card_rect.x() + fixture.card_rect.width();

    Point {
      x: working_area.left + card_right - inset - size / 2,
      y: working_area.top + fixture.card_rect.y() + inset + size / 2,
    }
  }

  /// Verifies that live windows are captured while displayed, that a
  /// minimized window's card shows the still captured live, and that two
  /// minimized windows of the same application form one two-layer card
  /// whose layers follow the minimize order.
  fn verify_pictures(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();

    // Both windows start as live windows of the displayed workspace. Wait
    // for the strip to open live capture sessions and receive frames.
    thread::sleep(Duration::from_millis(2000));

    // Live frames keep flowing: toggle window A to lime while it is live.
    fs::write(dir.join("toggle"), b"").unwrap();
    thread::sleep(Duration::from_millis(1500));

    // Minimize window A in the tree: its card shows the cached still.
    let lime_id = fixture.window_a.id();
    fixture.window_a.set_state(WindowState::Minimized);
    fixture.state.stage_manager.record_minimized(lime_id);
    fixture.sync();
    thread::sleep(Duration::from_millis(800));

    let shot = screenshot(&dir, &fixture.strip_rect);
    let green = color_fraction(&shot, &fixture.card_rect, Color::Green);
    println!("card A color: green={green:.2}");
    assert!(
      green > 0.5,
      "card A should show the cached live still (lime)"
    );

    // Minimizing window B groups both windows into one app card (both are
    // PowerShell processes), B in front because it was minimized last.
    let blue_id = fixture.window_b.id();
    fixture.window_b.set_state(WindowState::Minimized);
    fixture.state.stage_manager.record_minimized(blue_id);
    fixture.sync();
    thread::sleep(Duration::from_millis(800));

    let shot = screenshot(&dir, &fixture.strip_rect);
    let blue = color_fraction(&shot, &fixture.card_rect, Color::Blue);
    println!("card B front color: blue={blue:.2}");
    assert!(
      blue > 0.5,
      "the front layer should show window B's cached still (blue)"
    );

    // Re-minimizing window A (simulated by recording it again) moves it
    // to the front layer of the same card: its lime still was kept.
    fixture.state.stage_manager.record_minimized(lime_id);
    fixture.sync();
    thread::sleep(Duration::from_millis(800));

    let shot = screenshot(&dir, &fixture.strip_rect);
    let green = color_fraction(&shot, &fixture.card_rect, Color::Green);
    println!("card A front color: green={green:.2}");
    assert!(
      green > 0.5,
      "the front layer should show window A's cached still (lime)"
    );
  }

  /// Verifies that clicking a card emits `SwitchToCard` with the card's
  /// applications and all of its windows (front window first) and clicking
  /// its close button emits `CloseWindows` with all of them, without
  /// changing the foreground.
  fn verify_card_intents(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();

    // Both windows are minimized in one card, A in front (recorded last
    // in `verify_pictures`).
    let body = card_body_point(fixture, &fixture.card_rect);
    assert!(click(&dir, fixture.strip_hwnd, &body));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after card click: {intent:?}");
    assert_eq!(
      intent,
      StageIntent::SwitchToCard {
        app_keys: vec!["powershell".to_string()],
        window_ids: vec![fixture.window_a.id(), fixture.window_b.id()],
      }
    );

    let close = card_close_point(fixture);
    assert!(click(&dir, fixture.strip_hwnd, &close));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after close click: {intent:?}");
    assert_eq!(
      intent,
      StageIntent::CloseWindows {
        window_ids: vec![fixture.window_a.id(), fixture.window_b.id()]
      }
    );
  }

  /// Verifies that the placeholder card (a window minimized from the
  /// start that was never live, so it has no still) is drawn as a dark
  /// card surface rather than showing the desktop through, and that
  /// clicking it emits `SwitchToCard` with its application and window.
  fn verify_placeholder_card(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let card = fixture.placeholder_card_rect.clone();

    let shot = screenshot(&dir, &fixture.strip_rect);

    // The card is tilted about its outer (left) edge, so its dark surface
    // is tallest near that edge and shrinks towards its inner edge; the
    // sample is clear of the rounded corners, the centered icon and the
    // corner app icon.
    let card_height = card.width() * 112 / 176;
    let card_brightness =
      mean_brightness(&shot, &placeholder_sample(&card));

    // The top of the strip is above the centered page of cards: the
    // desktop behind the strip shows through there.
    let desktop = Rect::from_xy(
      fixture.strip_rect.width() / 2,
      4,
      fixture.strip_rect.width() / 2,
      8,
    );
    let desktop_brightness = mean_brightness(&shot, &desktop);

    println!(
      "placeholder card brightness: card={card_brightness:.1} \
       desktop={desktop_brightness:.1}"
    );
    assert!(
      card_brightness < 70.0,
      "the placeholder card should be a dark surface, got brightness \
       {card_brightness:.1}"
    );
    assert!(
      desktop_brightness < 70.0
        || card_brightness < desktop_brightness * 0.5,
      "the placeholder card should be much darker than the desktop \
       ({desktop_brightness:.1}) behind the strip"
    );

    // Trapezoid: compare the height of the dark surface in a column
    // near the outer edge with one 12 px inside the inner edge (clear
    // of the rounded corners); the corner app icon covers the bottom of
    // the outermost 18% of the card, so the outer column starts at 20%.
    let column =
      |x: i32| dark_column(&shot, x, card.y(), card.y() + card_height);
    let outer_x = card.x() + card.width() * 20 / 100;
    let inner_x = (card.x()..card.right)
      .rev()
      .find(|x| column(*x).is_some())
      .unwrap_or_else(|| panic!("expected a dark placeholder card"))
      - 12;
    let (outer_top, outer_bottom) = column(outer_x)
      .unwrap_or_else(|| panic!("no dark pixel at x {outer_x}"));
    let (inner_top, inner_bottom) = column(inner_x)
      .unwrap_or_else(|| panic!("no dark pixel at x {inner_x}"));
    let (outer_height, inner_height) =
      (outer_bottom - outer_top, inner_bottom - inner_top);

    println!(
      "placeholder card trapezoid: outer column {outer_x} = \
       {outer_height} px, inner column {inner_x} = {inner_height} px"
    );
    assert!(
      outer_height >= inner_height + 4,
      "the placeholder card should recede towards its inner edge, got \
       {outer_height} px at x {outer_x} and {inner_height} px at x \
       {inner_x}"
    );

    let point = card_body_point(fixture, &card);
    assert!(click(&dir, fixture.strip_hwnd, &point));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after placeholder click: {intent:?}");
    assert_eq!(
      intent,
      StageIntent::SwitchToCard {
        app_keys: vec!["placeholder-app".to_string()],
        window_ids: vec![fixture.window_c.id()],
      }
    );
  }

  /// Verifies the click-through input region of the overlay window: with
  /// cards on the strip, the window region covers only the drawn cards
  /// and their hit rectangles — not the blank strip above and below the
  /// page nor the side margins — so a hit test over the blank strip
  /// reaches the window behind it (the desktop) while a card still
  /// belongs to the strip.
  fn verify_input_region(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let strip_rect = fixture.strip_rect.clone();

    let region =
      probe_region(&dir).expect("the strip window should have a region");
    println!("strip input region: {region:?}");

    assert!(
      region.height() < strip_rect.height(),
      "the blank strip above and below the card page must be outside \
       the input region, got {region:?} in strip {strip_rect:?}"
    );
    assert!(
      region.width() < strip_rect.width(),
      "the side margins must be outside the input region, got \
       {region:?} in strip {strip_rect:?}"
    );

    let dispatcher = Dispatcher::mock();

    let blank = Point {
      x: strip_rect.x() + strip_rect.width() / 2,
      y: strip_rect.y() + 4,
    };
    let over_blank = dispatcher.window_from_point(&blank).ok().flatten();
    assert!(
      over_blank
        .is_none_or(|window| window.hwnd().0 != fixture.strip_hwnd),
      "a hit test over the blank strip must not reach the strip window"
    );

    let card = card_body_point(fixture, &fixture.card_rect);
    raise_strip_over(fixture.strip_hwnd, &card);
    let over_card = dispatcher.window_from_point(&card).ok().flatten();
    assert_eq!(
      over_card.map(|window| window.hwnd().0),
      Some(fixture.strip_hwnd),
      "a hit test over a card must still reach the strip window"
    );
  }

  /// Verifies drag to stage: a drag released inside the strip emits
  /// nothing and leaves the overlay window at the strip rect; a drag
  /// released outside the working area (on the taskbar, so only the cursor
  /// poll sees the release) emits nothing either; while a card is dragged
  /// out of the strip the overlay window covers the whole working area and
  /// the stage outline is drawn at the stage's inner edge, and the release
  /// emits `AddToStage` with the card's applications and all of its
  /// windows, after which the window shrinks back to the strip.
  fn verify_drag_to_stage(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let working_area = fixture.windows.working_area.clone();
    let bounds = fixture.windows.bounds.clone();
    let scale = fixture.windows.scale_factor;
    let strip_rect = fixture.strip_rect.clone();
    let body = card_body_point(fixture, &fixture.card_rect);

    // The placeholder application has a visible window next to the two
    // minimized PowerShell windows.
    assert_eq!(fixture.window_d.state(), WindowState::Tiling);

    // A drag released inside the strip (the empty area above the page) is
    // cancelled.
    let inside = Point {
      x: working_area.left + strip_rect.width() / 2,
      y: working_area.top + 8,
    };
    drag(&dir, fixture.strip_hwnd, &body, &inside);
    thread::sleep(Duration::from_millis(400));
    assert!(
      fixture.intent_rx.try_recv().is_err(),
      "a drag released inside the strip must emit no intent"
    );
    assert_eq!(
      probe_rect(&dir),
      strip_rect,
      "the strip window must keep the strip rect"
    );

    // A drag released on the taskbar below the working area is outside the
    // enlarged window, so only the cursor poll sees the release: also
    // cancelled. Skipped when no taskbar lies below the working area.
    if bounds.bottom > working_area.bottom {
      let taskbar = Point {
        x: working_area.left + working_area.width() / 2,
        y: working_area.bottom + (bounds.bottom - working_area.bottom) / 2,
      };
      drag(&dir, fixture.strip_hwnd, &body, &taskbar);
      thread::sleep(Duration::from_millis(400));
      assert!(
        fixture.intent_rx.try_recv().is_err(),
        "a drag released on the taskbar must emit no intent"
      );
      assert_eq!(probe_rect(&dir), strip_rect);
    }

    // Drag the PowerShell card out of the strip and hold it over the
    // stage.
    let stage_point = Point {
      x: working_area.left + working_area.width() / 2,
      y: body.y,
    };
    let held =
      HeldDrag::start(&dir, fixture.strip_hwnd, &body, &stage_point);

    let rect_during = probe_rect(&dir);
    println!("strip window during drag: {rect_during:?}");
    assert_eq!(
      rect_during, working_area,
      "the overlay window must cover the working area while a card is \
       dragged"
    );
    assert!(
      probe_region(&dir).is_none(),
      "a dragged card keeps the whole enlarged window interactive"
    );

    // The stage outline runs along the stage's inner edge: the strip ends
    // at the working area's left plus the strip width, and the outline
    // covers its 2 px there.
    let stroke =
      scaled(STAGE_HIGHLIGHT_WIDTH, design_unit(&fixture.config, scale));
    let sample = Rect::from_xy(
      working_area.left + strip_rect.width(),
      working_area.top + working_area.height() / 2 - 20,
      stroke,
      40,
    );
    let shot = screenshot(&dir, &sample);
    let highlight = highlight_fraction(&shot);
    println!("stage outline fraction: {highlight:.2}");
    assert!(
      highlight > 0.6,
      "the stage outline should be drawn at the stage's inner edge, got \
       {highlight:.2}"
    );

    held.release();

    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after drag to stage: {intent:?}");
    let expected = StageIntent::AddToStage {
      app_keys: vec!["powershell".to_string()],
      window_ids: vec![fixture.window_a.id(), fixture.window_b.id()],
    };
    assert_eq!(intent, expected);
    assert!(fixture.intent_rx.try_recv().is_err(), "one intent per drag");

    let rect_after = probe_rect(&dir);
    println!("strip window after drop: {rect_after:?}");
    assert_eq!(
      rect_after, strip_rect,
      "the strip window must shrink back to the strip rect after the drop"
    );
  }

  /// Verifies the effect of an `AddToStage` intent applied like
  /// `apply_intent` does on the WM thread: the PowerShell card is grouped
  /// with the visible placeholder application and its windows are
  /// restored; minimizing a PowerShell window again merges it with the
  /// placeholder window into one group card on the one-card page, and
  /// clicking that card switches to the whole group.
  fn verify_add_to_stage_keeps_the_group(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let window_ids = vec![fixture.window_a.id(), fixture.window_b.id()];

    // The visible application of the card's workspace is the placeholder
    // application; group with it, then restore the card's windows.
    let visible_apps =
      intent::stage_group_keys(&fixture.root, &window_ids);
    println!("applications grouped with the card: {visible_apps:?}");
    assert_eq!(visible_apps, vec!["placeholder-app".to_string()]);

    fixture
      .state
      .stage_manager
      .group(&["powershell".to_string()], &visible_apps);
    fixture.window_a.set_state(WindowState::Tiling);
    fixture.window_b.set_state(WindowState::Tiling);
    fixture.sync();
    assert_eq!(
      fixture.state.stage_manager.groups().groups(),
      &[vec![
        "placeholder-app".to_string(),
        "powershell".to_string()
      ]]
    );

    // Minimizing the PowerShell window again puts it on one group card
    // with the placeholder window (the only card, on the centered
    // one-card page); clicking it switches to the whole group: the group
    // survived being added to the stage.
    fixture.window_a.set_state(WindowState::Minimized);
    fixture
      .state
      .stage_manager
      .record_minimized(fixture.window_a.id());
    fixture.sync();
    thread::sleep(Duration::from_millis(800));

    let body = card_body_point(fixture, &fixture.group_card_rect);
    assert!(click(&dir, fixture.strip_hwnd, &body));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after grouped card click: {intent:?}");
    let (grouped_apps, grouped_windows) = grouped_card(fixture);
    assert_eq!(
      intent,
      StageIntent::SwitchToCard {
        app_keys: grouped_apps,
        window_ids: grouped_windows,
      }
    );
    assert_eq!(
      fixture.state.stage_manager.groups().groups(),
      &[vec![
        "placeholder-app".to_string(),
        "powershell".to_string()
      ]],
      "the switch keeps the group"
    );
  }

  /// Whether a pixel matches the light-blue stage outline
  /// (`rgba(0.40, 0.64, 1.0, 0.95)`) composited over any background.
  fn is_highlight(pixel: [u8; 3]) -> bool {
    let [r, g, b] = pixel;

    b > 200 && b > r + 60 && g > r
  }

  /// Fraction of pixels of a screenshot that match the stage outline
  /// color.
  fn highlight_fraction(shot: &RgbImage) -> f64 {
    let mut matching = 0_u32;
    let mut total = 0_u32;

    for pixel in shot.pixels() {
      total += 1;

      if is_highlight(pixel.0) {
        matching += 1;
      }
    }

    f64::from(matching) / f64::from(total)
  }

  /// Applications and windows of the grouped card: both applications
  /// sorted, and both minimized windows front window first (window B is
  /// visible and stays out of the card).
  fn grouped_card(fixture: &Fixture) -> (Vec<String>, Vec<uuid::Uuid>) {
    (
      vec!["placeholder-app".to_string(), "powershell".to_string()],
      vec![fixture.window_a.id(), fixture.window_c.id()],
    )
  }

  /// Opens the context menu of the grouped card and clicks its item
  /// `index` (1 = `Ungroup`, 2 = `Close all windows`); asserts that the
  /// menu opened, closed on the click and left the foreground window
  /// unchanged, and returns the reported intent.
  fn click_menu_item(fixture: &mut Fixture, index: i32) -> StageIntent {
    let body = card_body_point(fixture, &fixture.group_card_rect);
    let strip_hwnd = fixture.strip_hwnd;
    let output = menu(
      &fixture.helper.dir,
      strip_hwnd,
      &body,
      "item",
      menu_item_offset(fixture, index),
      None,
    );

    assert_eq!(
      value_of(&output, "MENU_OPEN"),
      "1",
      "item {index}: the context menu must open"
    );
    assert_eq!(
      value_of(&output, "MENU_CLOSED"),
      "1",
      "item {index}: clicking the item must close the menu"
    );
    assert_eq!(
      value_of(&output, "FG_SAME"),
      "True",
      "item {index}: the foreground window must be restored"
    );

    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after menu item {index}: {intent:?}");
    assert!(
      fixture.intent_rx.try_recv().is_err(),
      "item {index}: one intent per click"
    );

    intent
  }

  /// Verifies that Escape dismisses the grouped card's context menu: a
  /// right click opens the native popup menu (a visible `#32768` window of
  /// this process, drawn over the click point), Escape closes it with the
  /// foreground window unchanged and no intent, and a left click right
  /// afterwards is not swallowed.
  fn verify_menu_dismissal(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let working_area = fixture.windows.working_area.clone();
    let (grouped_apps, grouped_windows) = grouped_card(fixture);
    let body = card_body_point(fixture, &fixture.group_card_rect);

    let output = menu(
      &dir,
      fixture.strip_hwnd,
      &body,
      "esc",
      (0, 0),
      Some(&fixture.strip_rect),
    );
    assert_eq!(
      value_of(&output, "MENU_OPEN"),
      "1",
      "the context menu must open"
    );
    assert_eq!(
      value_of(&output, "MENU_CLOSED"),
      "1",
      "Escape must dismiss the context menu"
    );
    assert_eq!(
      value_of(&output, "FG_SAME"),
      "True",
      "the foreground window must be restored after the menu closes"
    );

    // The menu unfolds from the click point over the card: the area right
    // of the click point inside the strip shows the menu in the first
    // screenshot and the card again in the second.
    let shot_open = load_shot(&dir, "context-menu.png");
    let shot_closed = load_shot(&dir, "context-menu-closed.png");
    let menu_area = Rect::from_xy(
      body.x - working_area.left + 6,
      body.y - working_area.top + 2,
      fixture.strip_rect.width() / 3,
      36,
    );
    let menu_changed =
      differing_fraction(&shot_open, &shot_closed, &menu_area);
    println!(
      "context menu area changed: {menu_changed:.2} (screenshot {})",
      dir.join("context-menu.png").display()
    );
    assert!(
      menu_changed > 0.3,
      "the context menu should be drawn at the click point, got \
       {menu_changed:.2} changed pixels"
    );

    assert!(
      fixture.intent_rx.try_recv().is_err(),
      "dismissing the menu must report no intent"
    );

    // The left click right after the menu closed is not swallowed.
    assert!(click(&dir, fixture.strip_hwnd, &body));
    let intent = recv_intent(&mut fixture.intent_rx);
    println!("intent after grouped card click: {intent:?}");
    assert_eq!(
      intent,
      StageIntent::SwitchToCard {
        app_keys: grouped_apps,
        window_ids: grouped_windows,
      }
    );
    assert!(fixture.intent_rx.try_recv().is_err());
  }

  /// Verifies that `Ungroup` reports `UngroupCard`, and that applying it
  /// (as `apply_intent` does) splits the grouped card back into the
  /// PowerShell card and the dark placeholder card; then groups both cards
  /// again by dragging, as the later phases expect one grouped card.
  fn verify_menu_ungroup(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let (grouped_apps, _) = grouped_card(fixture);

    let intent = click_menu_item(fixture, 1);
    assert_eq!(
      intent,
      StageIntent::UngroupCard {
        app_keys: grouped_apps.clone(),
      }
    );

    fixture.state.stage_manager.ungroup(&grouped_apps);
    fixture.sync();
    thread::sleep(Duration::from_millis(1200));

    let shot = screenshot(&dir, &fixture.strip_rect);
    let green = color_fraction(&shot, &fixture.card_rect, Color::Green);
    println!("ungrouped PowerShell card color: green={green:.2}");
    assert!(
      green > 0.5,
      "after ungrouping, the PowerShell card should show window A's lime \
       still on the two-card page"
    );

    let placeholder = mean_brightness(
      &shot,
      &placeholder_sample(&fixture.placeholder_card_rect),
    );
    println!("ungrouped placeholder card brightness: {placeholder:.1}");
    assert!(
      placeholder < 70.0,
      "after ungrouping, the placeholder card should be drawn again, got \
       brightness {placeholder:.1}"
    );

    // Group the two cards again, as the later phases expect one group
    // card. Dragging a card to the stage only groups it with visible
    // applications, so the group is set like `apply_intent` does for an
    // `AddToStage` whose workspace shows the placeholder application.
    fixture.state.stage_manager.group(
      &["powershell".to_string()],
      &["placeholder-app".to_string()],
    );
    fixture.sync();
    thread::sleep(Duration::from_millis(1200));

    let shot = screenshot(&dir, &fixture.strip_rect);
    let green =
      color_fraction(&shot, &fixture.group_card_rect, Color::Green);
    println!("regrouped card color: green={green:.2}");
    assert!(
      green > 0.5,
      "the regrouped card should show window A's lime still on the \
       one-card page"
    );
  }

  /// Verifies that `Close all windows` reports `CloseWindows` with every
  /// window of the grouped card.
  fn verify_menu_close_all(fixture: &mut Fixture) {
    let (_, grouped_windows) = grouped_card(fixture);

    let intent = click_menu_item(fixture, 2);
    assert_eq!(
      intent,
      StageIntent::CloseWindows {
        window_ids: grouped_windows,
      }
    );
  }

  /// Verifies the context menu of the grouped card: Escape dismisses it
  /// cleanly, `Ungroup` and `Close all windows` report their intents, and
  /// the grouped card is restored for the later phases.
  fn verify_context_menu(fixture: &mut Fixture) {
    verify_menu_dismissal(fixture);
    verify_menu_ungroup(fixture);
    verify_menu_close_all(fixture);
  }

  /// Restores both windows (live again), waits for their live capture
  /// sessions to restart, toggles window A back to red, then minimizes it
  /// again so the grouped card shows the refreshed red still.
  fn verify_capture_plan_follows_snapshot(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();

    // Restore both windows: they become live windows again.
    fixture.window_a.set_state(WindowState::Tiling);
    fixture.window_b.set_state(WindowState::Tiling);
    fixture.sync();

    // Wait for the restarted live sessions, then toggle window A back to
    // red, and minimize it again.
    let _ = fs::remove_file(dir.join("toggle"));
    thread::sleep(Duration::from_millis(1500));

    fixture.window_a.set_state(WindowState::Minimized);
    let restored_id = fixture.window_a.id();
    fixture.state.stage_manager.record_minimized(restored_id);
    fixture.sync();
    thread::sleep(Duration::from_millis(800));

    // The group card still shares the page with the placeholder card,
    // which was never restored, and stays on the one-card page.
    let shot = screenshot(&dir, &fixture.strip_rect);
    let red = color_fraction(&shot, &fixture.group_card_rect, Color::Red);
    println!("restored card A color: red={red:.2}");
    assert!(
      red > 0.5,
      "card A should show the refreshed still after being restored live"
    );
  }

  /// Verifies that pausing hides the strip window and unpausing shows
  /// it again, without changing the foreground window.
  fn verify_pause(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();

    fixture.state.stage_manager.set_paused(true);
    println!("paused: {}", probe(&dir, Some(false)).trim());

    fixture.state.stage_manager.set_paused(false);
    let probe_output = probe(&dir, Some(true));
    println!("unpaused: {}", probe_output.trim());
    assert_eq!(value_of(&probe_output, "FG_OURS"), "False");

    // One screenshot of the strip for visual confirmation.
    screenshot(&dir, &fixture.strip_rect)
      .save(dir.join("strip.png"))
      .unwrap();
    println!("strip screenshot: {}", dir.join("strip.png").display());
  }

  /// Verifies live cards: a WM-initiated minimize of a window of the
  /// displayed workspace (window B, through `update_window_state`, which
  /// `ToggleMinimized` and a stage switch run) cloaks the window instead
  /// of minimizing it and converts its WM state at once — the window is
  /// cloaked and not iconic, no OS minimize is requested, it is a card and
  /// a live window of the snapshot, and its flight into the card is queued
  /// from its frame rect — and the card keeps updating while the window is
  /// cloaked: the helper turns the window green and the card shows green.
  /// A WM-initiated restore then defers the native side until the flight
  /// lands: the window stays cloaked through an early `land_due`, and the
  /// landing uncloaks it, visible and not iconic.
  fn verify_live_card(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    // The landing runs the WM's sync, which spawns tasks on the runtime.
    let _runtime_guard = fixture.runtime_handle.clone().enter();

    let window_b: WindowContainer = fixture.window_b.clone().into();
    let window_id = window_b.id();
    let native_b = NativeWindow::from_handle(fixture.windows.hwnd_b);
    let frame =
      crate::commands::general::window_frame_rect(&window_b).unwrap();
    assert!(
      !native_b.is_cloaked().unwrap(),
      "window B starts visible and uncloaked"
    );

    // Minimize window B like a stage switch does (`ToggleMinimized` for a
    // card click records the minimize, so the group is kept).
    fixture
      .state
      .stage_manager
      .note_switch_minimized(&[window_id]);
    let minimized = crate::commands::window::update_window_state(
      window_b,
      WindowState::Minimized,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();

    assert_eq!(minimized.state(), WindowState::Minimized);
    assert!(
      fixture.state.stage_manager.is_live_card(window_id),
      "a WM-initiated minimize becomes a live card at once"
    );
    assert!(
      !minimized.is_minimize_pending(Instant::now()),
      "no OS minimize is requested for a live card"
    );
    wait_until("window B to be cloaked", || {
      native_b.is_cloaked().unwrap_or(false)
    });
    assert!(
      !native_b.is_minimized().unwrap(),
      "a live card is natively restored, not minimized"
    );
    assert!(
      fixture
        .state
        .stage_manager
        .pending_flights
        .iter()
        .any(|(_, flight)| flight.window_id == window_id
          && flight.window_rect == frame),
      "the flight into the card starts from the window's frame rect"
    );

    // The window is both a card and a live window of the snapshot.
    fixture.sync();
    let snapshot = fixture
      .state
      .stage_manager
      .snapshot_of(&fixture.state.root_container, &fixture.config);
    let strip = &snapshot.monitors[0];
    assert!(
      strip
        .live_windows
        .iter()
        .any(|window| window.window_id == window_id),
      "a live card keeps its capture session"
    );
    assert!(
      strip.cards.iter().any(|card| card
        .windows
        .iter()
        .any(|window| window.window_id == window_id)),
      "a live card is a card like any minimized window"
    );

    // Let the flight land, then turn the cloaked window green: its card
    // follows, because the window keeps rendering while cloaked.
    thread::sleep(Duration::from_millis(600));
    fs::write(dir.join("toggle-b"), b"").unwrap();
    thread::sleep(Duration::from_millis(1500));

    let shot = screenshot(&dir, &fixture.strip_rect);
    let green =
      color_fraction(&shot, &fixture.group_card_rect, Color::Green);
    println!(
      "live card color after turning window B green: green={green:.2} \
       (screenshot {})",
      dir.join("live-card.png").display(),
    );
    shot.save(dir.join("live-card.png")).unwrap();
    assert!(
      green > 0.5,
      "a live card shows what its window displays while cloaked, got \
       green={green:.2}"
    );

    let _ = fs::remove_file(dir.join("toggle-b"));
    thread::sleep(Duration::from_millis(800));

    restore_live_card(fixture, window_id);
  }

  /// Restores the live card `window_id` (window B) like a card click does:
  /// the native side waits for the landing — the window stays cloaked
  /// through an early `land_due`, and the landing uncloaks it, visible and
  /// not iconic, at its layout rect.
  fn restore_live_card(fixture: &mut Fixture, window_id: uuid::Uuid) {
    let native_b = NativeWindow::from_handle(fixture.windows.hwnd_b);

    let container = fixture
      .state
      .container_by_id(window_id)
      .unwrap()
      .as_window_container()
      .unwrap();
    let restored = crate::commands::window::update_window_state(
      container,
      WindowState::Tiling,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();

    assert_eq!(restored.state(), WindowState::Tiling);
    assert!(
      fixture.state.stage_manager.is_in_flight(window_id),
      "a live card's restore is deferred until its flight lands"
    );
    assert!(!fixture.state.stage_manager.is_live_card(window_id));

    // The mock tree's minimized-from-the-start windows (A, C) share
    // visible native handles: the WM's sync would minimize those (see
    // `make_minimized_containers_faithful`), so their redraws are dropped.
    for window in [
      fixture.window_a.clone().into(),
      fixture.window_c.clone().into(),
    ] as [WindowContainer; 2]
    {
      fixture
        .state
        .pending_sync
        .dequeue_container_from_redraw(window);
    }

    fixture.sync();
    crate::stage_manager::flight::land_due(
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    assert!(
      fixture.state.stage_manager.is_in_flight(window_id),
      "nothing lands before the landing time"
    );
    assert!(
      native_b.is_cloaked().unwrap(),
      "the window stays cloaked while its flight runs"
    );

    thread::sleep(Duration::from_millis(400));
    crate::stage_manager::flight::land_due(
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    assert!(!fixture.state.stage_manager.is_in_flight(window_id));
    wait_until("window B to be uncloaked at the landing", || {
      !native_b.is_cloaked().unwrap_or(true)
    });
    // The native restore is asynchronous (`WPF_ASYNCWINDOWPLACEMENT`).
    wait_until("window B to be natively restored at the landing", || {
      !native_b.is_minimized().unwrap_or(true)
    });

    if let WindowContainer::TilingWindow(window) = restored {
      fixture.window_b = window;
    }
  }

  /// Verifies the OS-initiated minimize of a window of the displayed
  /// workspace (title bar, taskbar button): `handle_window_minimized`
  /// converts the window to a live card by cloaking it and restoring it
  /// natively — without activating it. An activating restore would make
  /// the still-cloaked window the OS foreground window, and the
  /// foreground event that follows is taken for an OS-initiated restore
  /// by `handle_window_focused`: the card would come right back as a
  /// window (observed on the real desktop: the card restored itself about
  /// 12 ms after the minimize). The events the natively restored window
  /// produces (minimize end, hidden, and a shown event while the window
  /// is still cloaked) leave the live card alone.
  fn verify_os_minimized_live_card(fixture: &mut Fixture) {
    let _runtime_guard = fixture.runtime_handle.clone().enter();

    let window_b: WindowContainer = fixture.window_b.clone().into();
    let window_id = window_b.id();
    let native_b = NativeWindow::from_handle(fixture.windows.hwnd_b);
    assert!(!native_b.is_cloaked().unwrap());

    // The OS minimizes window B natively, like a title-bar minimize does.
    native_b.minimize().unwrap();
    wait_until("window B to be minimized natively", || {
      native_b.is_minimized().unwrap_or(false)
    });

    // The WM handles the OS minimize event.
    crate::events::handle_window_minimized(
      &native_b,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    fixture.sync();

    // The native restore of the card must not activate the window: an
    // activation makes the still-cloaked window the foreground window
    // and fires the focus event `handle_window_focused` takes for an
    // OS-initiated restore, which restores the card (observed on the real
    // desktop). The foreground is sampled from the moment the conversion
    // requested the restore, every 5 ms. Whether the OS lets the restore
    // activate the window depends on the machine (on the real desktop it
    // did; with the smoke test's helper it refuses the cloaked window),
    // so this check is not always red for an activating restore — the
    // follow-up events below are.
    let mut became_foreground = false;
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
      became_foreground |= fixture.state.dispatcher.focused_window().ok()
        == Some(native_b.clone());

      thread::sleep(Duration::from_millis(5));
    }

    let card = fixture
      .state
      .container_by_id(window_id)
      .unwrap()
      .as_window_container()
      .unwrap();
    assert_eq!(card.state(), WindowState::Minimized);
    assert!(
      fixture.state.stage_manager.is_live_card(window_id),
      "an OS-initiated minimize becomes a live card"
    );
    wait_until("window B to be cloaked and restored natively", || {
      native_b.is_cloaked().unwrap_or(false)
        && !native_b.is_minimized().unwrap_or(true)
    });
    assert!(
      !became_foreground,
      "restoring the live card natively must not activate it"
    );

    // The events the natively restored window produces still arrive:
    // none of them restores the card. A shown event for a still-cloaked
    // live card is not an uncloak either.
    crate::events::handle_window_minimize_ended(
      &native_b,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    crate::events::handle_window_hidden(
      &native_b,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    crate::events::handle_window_shown(
      native_b.clone(),
      &mut fixture.state,
      &mut fixture.user_config,
    )
    .unwrap();
    assert!(
      fixture.state.stage_manager.is_live_card(window_id),
      "follow-up events leave the live card alone"
    );
    assert_eq!(card.state(), WindowState::Minimized);

    restore_live_card(fixture, window_id);
  }

  /// A running flight probe helper: it waits for a `go` file and then
  /// captures a screen region and the strip overlay window's rectangle
  /// every few milliseconds while a flight runs.
  struct FlightProbe {
    /// The helper process, until it exited or was killed.
    child: Option<Child>,

    /// Scratch directory holding the helper's trigger files.
    dir: PathBuf,
  }

  impl FlightProbe {
    /// Starts the probe for a screen region (or without screenshots when
    /// `region` is `None`); waits until it listens for `go`.
    fn start(dir: &Path, region: Option<&Rect>) -> Self {
      let _ = fs::remove_file(dir.join("go"));
      let _ = fs::remove_file(dir.join("flight_ready"));
      let _ = fs::remove_file(dir.join("flight_done"));
      let (x, y, w, h) = region.map_or((0, 0, 0, 0), |rect| {
        (rect.x(), rect.y(), rect.width(), rect.height())
      });

      let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(dir.join("flight.ps1"))
        .args([
          &std::process::id().to_string(),
          &dir.to_string_lossy().to_string(),
          &dir.join("flight-mid.png").to_string_lossy().to_string(),
          &dir.join("flight-after.png").to_string_lossy().to_string(),
          &x.to_string(),
          &y.to_string(),
          &w.to_string(),
          &h.to_string(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

      let probe = Self {
        child: Some(child),
        dir: dir.to_path_buf(),
      };

      wait_until("the flight probe to listen", || {
        dir.join("flight_ready").exists()
      });

      probe
    }

    /// Starts the flight, waits for the probe to finish its observations
    /// and returns its report.
    fn go(mut self) -> String {
      fs::write(self.dir.join("go"), b"").unwrap();

      wait_until("the flight probe to finish", || {
        self.dir.join("flight_done").exists()
      });

      if let Some(mut child) = self.child.take() {
        let _ = child.wait();
      }

      fs::read_to_string(self.dir.join("flight.txt")).unwrap()
    }
  }

  impl Drop for FlightProbe {
    fn drop(&mut self) {
      if let Some(mut child) = self.child.take() {
        let _ = child.kill();
        let _ = child.wait();
      }
    }
  }

  /// Overlay width and final rect reported by a flight probe.
  fn flight_report(report: &str) -> (i32, Rect) {
    (
      value_of(report, "MAX_W").parse().unwrap(),
      parse_rect(value_of(report, "FINAL")),
    )
  }

  /// Verifies that minimizing a window of the displayed workspace draws
  /// its picture flying into its card: the picture is drawn on the stage
  /// mid-flight (the band between the strip and the window changes, and
  /// shows the desktop again once the flight landed), the overlay window
  /// covers the working area while the flight is active and shrinks back
  /// to the strip rect afterwards.
  fn verify_flight_into_card(fixture: &mut Fixture) {
    let dir = fixture.helper.dir.clone();
    let working_area = fixture.windows.working_area.clone();
    let strip_rect = fixture.strip_rect.clone();

    // Window A is minimized in the mock tree and is the front window of
    // the grouped card; its still is in the strip.
    assert_eq!(fixture.window_a.state(), WindowState::Minimized);
    let frame = NativeWindow::from_handle(fixture.windows.hwnd_a)
      .frame()
      .unwrap();
    let card = fixture.group_card_rect.translate_to_coordinates(
      working_area.left + fixture.group_card_rect.x(),
      working_area.top + fixture.group_card_rect.y(),
    );
    println!("flight from {frame:?} to {card:?}");

    // The band right of the strip, over the y range the flight picture
    // sweeps (from the window's frame to the card): the card-wide still
    // travelling from window A's frame to the grouped card covers part
    // of it at every instant of the flight, and nothing covers it once
    // the flight landed.
    let band = Rect::from_xy(
      working_area.left + strip_rect.width(),
      frame.top.min(card.top),
      20,
      frame.bottom.max(card.bottom) - frame.top.min(card.top),
    );
    let baseline = screenshot(&dir, &band);

    let probe = FlightProbe::start(&dir, Some(&band));
    fixture.state.stage_manager.fly_to_card(
      "DISPLAY1",
      fixture.window_a.id(),
      frame,
    );
    fixture.sync();
    let report = probe.go();
    println!("flight into card probe: {}", report.trim());

    let (max_width, final_rect) = flight_report(&report);
    assert_eq!(
      max_width,
      working_area.width(),
      "the overlay window must cover the working area while a window flies"
    );
    assert_eq!(
      final_rect, strip_rect,
      "the overlay window must shrink back to the strip rect after the \
       flight"
    );

    let local_band = Rect::from_xy(0, 0, band.width(), band.height());
    let mid = load_shot(&dir, "flight-mid.png");
    let after = load_shot(&dir, "flight-after.png");
    let mid_changed = differing_fraction(&baseline, &mid, &local_band);
    let after_changed = differing_fraction(&baseline, &after, &local_band);
    println!(
      "flight into card pixels: mid={mid_changed:.2} after={after_changed:.2}"
    );

    // The picture is at least a card height tall (112 px) over the ~500 px
    // band while it flies.
    assert!(
      mid_changed > 0.1,
      "the flying picture should be drawn on the stage mid-flight, got \
       {mid_changed:.2} changed pixels"
    );
    assert!(
      after_changed < 0.05,
      "the stage should show the desktop again after the flight, got \
       {after_changed:.2} changed pixels"
    );
  }

  /// A minimized tiling-like container of the flight phase window, so the
  /// automatic switch phase can address it.
  fn attach_flight_window(
    fixture: &mut Fixture,
    native: &NativeWindow,
  ) -> WindowContainer {
    let container = NonTilingWindow::mock()
      .title("smoke-flight".to_string())
      .process_name("flight-app".to_string())
      .native(native.clone())
      .call();
    container.set_state(WindowState::Minimized);

    let container: crate::models::Container = container.into();
    attach_container(&container, &fixture.displayed.clone().into(), None)
      .unwrap();

    container.as_window_container().unwrap()
  }

  /// Converts the mock tree's minimized-from-the-start windows (A and C)
  /// from tiling containers with a minimized state into the non-tiling
  /// minimized containers the WM would have, without touching their
  /// native windows (their pending-minimize flag is set first, so the
  /// state change calls no platform API).
  ///
  /// The WM's sync, which the later phases run, then neither redraws them
  /// as tiling windows nor minimizes their native handles: window C's
  /// container shares window B's handle, which must stay visible.
  fn make_minimized_containers_faithful(fixture: &mut Fixture) {
    let minimized: [WindowContainer; 2] = [
      fixture.window_a.clone().into(),
      fixture.window_c.clone().into(),
    ];

    for window in minimized {
      window.set_state(WindowState::Tiling);
      window.update_native_properties(|properties| {
        properties.is_minimized = true;
      });

      crate::commands::window::update_window_state(
        window,
        WindowState::Minimized,
        &mut fixture.state,
        &fixture.user_config,
      )
      .unwrap();
    }

    // The conversion queued the two containers for a redraw like a real
    // minimize would; the WM's sync would then minimize their (shared,
    // visible) native windows, which the real event never does because its
    // window is already minimized. Drop those redraws.
    fixture.state.pending_sync.clear();
    assert!(
      !NativeWindow::from_handle(fixture.windows.hwnd_b)
        .is_minimized()
        .unwrap(),
      "converting the mock containers must not minimize window B"
    );
  }

  /// Verifies a WM-initiated restore of a minimized window: the window's
  /// picture flies out of its card for 220 ms while the window itself
  /// stays natively minimized, and only the landing (`flight::land_due`,
  /// which the WM event loop runs when the landing time elapses) restores
  /// the window; the overlay window covers the working area during the
  /// flight and is back at the strip rect afterwards.
  fn verify_deferred_restore(fixture: &mut Fixture) -> WindowContainer {
    let dir = fixture.helper.dir.clone();
    let working_area = fixture.windows.working_area.clone();
    let strip_rect = fixture.strip_rect.clone();
    // The landing runs the WM's sync, which spawns tasks on the runtime.
    let _runtime_guard = fixture.runtime_handle.clone().enter();

    make_minimized_containers_faithful(fixture);

    // The fourth helper window (lime) appears and is minimized natively.
    fs::write(dir.join("show-d"), b"").unwrap();
    let native_d = NativeWindow::from_handle(fixture.windows.hwnd_d);
    wait_until("window D to appear", || {
      native_d.is_visible().unwrap_or(false)
    });
    native_d.minimize().unwrap();
    wait_until("window D to be minimized", || {
      native_d.is_minimized().unwrap_or(false)
    });

    // The window is minimized on the displayed workspace; restoring it
    // through `update_window_state` is what `ToggleMinimized` runs.
    let container = attach_flight_window(fixture, &native_d);
    let window_id = container.id();

    // The strip shows the window's card, so its flight starts from it.
    fixture.sync();
    thread::sleep(Duration::from_millis(400));

    let probe = FlightProbe::start(&dir, None);
    let restored = crate::commands::window::update_window_state(
      container,
      WindowState::Tiling,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    let restored_id = restored.id();
    assert_eq!(restored_id, window_id);

    // The native restore is deferred until the flight lands.
    assert!(
      fixture.state.stage_manager.is_in_flight(restored_id),
      "a WM-initiated restore must be deferred until its flight lands"
    );
    fixture.sync();

    // The landing time has not come yet: nothing is restored.
    crate::stage_manager::flight::land_due(
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    assert!(fixture.state.stage_manager.is_in_flight(restored_id));
    assert!(
      native_d.is_minimized().unwrap_or(false),
      "the window must stay minimized until its flight lands"
    );

    // Let the flight run out (the probe observes for 450 ms): the overlay
    // window covered the working area and shrank back, and the window is
    // still minimized even though its flight is over.
    let report = probe.go();
    println!("restore flight probe: {}", report.trim());
    let (max_width, final_rect) = flight_report(&report);
    assert_eq!(
      max_width,
      working_area.width(),
      "the overlay window must cover the working area while the window flies"
    );
    assert_eq!(
      final_rect, strip_rect,
      "the overlay window must shrink back to the strip rect after the \
       flight"
    );
    assert!(
      native_d.is_minimized().unwrap_or(false),
      "the window must stay minimized until the landing runs"
    );

    // Landing restores the window natively and focuses it when it is the
    // focused container.
    crate::stage_manager::flight::land_due(
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    assert!(!fixture.state.stage_manager.is_in_flight(restored_id));
    wait_until("window D to be restored at landing", || {
      !native_d.is_minimized().unwrap_or(true)
    });
    // `handle_window_minimize_ended` for the delayed restore is a no-op:
    // the window's WM state is already visible.
    crate::events::handle_window_minimize_ended(
      &native_d,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    assert_eq!(
      fixture
        .state
        .container_by_id(restored_id)
        .unwrap()
        .as_window_container()
        .unwrap()
        .state(),
      WindowState::Tiling
    );

    // Let the live capture session of the restored window deliver its
    // still for the automatic switch phase.
    thread::sleep(Duration::from_millis(800));

    fixture
      .state
      .container_by_id(restored_id)
      .unwrap()
      .as_window_container()
      .unwrap()
  }

  /// Shows the fifth helper window (resizable, so the WM manages it as a
  /// tiling window) and manages it as a new window of the displayed
  /// workspace; returns it.
  ///
  /// The stage switches inside `manage_window`: the new window is the
  /// WM's focused container, so no entering mark is left for a later focus
  /// event — the switch already ran before the event's sync lays the
  /// window out.
  fn manage_entering_window(fixture: &mut Fixture) -> WindowContainer {
    let dir = fixture.helper.dir.clone();

    fs::write(dir.join("show-e"), b"").unwrap();
    let native_e = NativeWindow::from_handle(fixture.windows.hwnd_e);
    wait_until("window E to appear", || {
      native_e.is_visible().unwrap_or(false)
    });

    fixture.state.set_has_initialized(true);
    // Earlier phases' minimize events set this; the switch at manage time
    // restarts the focus override afresh.
    fixture.state.unmanaged_or_minimized_timestamp = None;
    crate::commands::window::manage_window(
      native_e.clone(),
      None,
      &mut fixture.state,
      &mut fixture.user_config,
    )
    .unwrap();

    let window_e = fixture.state.window_from_native(&native_e).unwrap();
    println!("new window managed: {window_e}");
    assert_eq!(window_e.state(), WindowState::Tiling);
    assert!(
      fixture.state.unmanaged_or_minimized_timestamp.is_some(),
      "the stage switched inside manage_window"
    );
    assert!(
      !fixture.state.stage_manager.take_entering(window_e.id()),
      "a window that switched the stage at manage time keeps no entering \
       mark"
    );

    window_e
  }

  /// Verifies the automatic stage switch: a new window switches the stage
  /// when it is managed, before its first layout — the other applications'
  /// visible windows become live cards at once (their WM state is
  /// `Minimized`, their windows are cloaked and not iconic, and the flight
  /// into their cards starts from the frame rects they had on the stage,
  /// while the windows of the entering window's own application and group
  /// are untouched) — and the strip shows the new card afterwards.
  fn verify_automatic_switch(
    fixture: &mut Fixture,
    flight_window: &WindowContainer,
  ) {
    let dir = fixture.helper.dir.clone();
    let working_area = fixture.windows.working_area.clone();
    let strip_rect = fixture.strip_rect.clone();
    // The WM's sync spawns tasks on the runtime.
    let _runtime_guard = fixture.runtime_handle.clone().enter();

    let flight_window_id = flight_window.id();

    let probe = FlightProbe::start(&dir, None);
    let window_e = manage_entering_window(fixture);

    assert_became_live_card(fixture, flight_window);

    // The flight into the card starts from the frame rect the window had
    // on the stage when its minimize was requested (after the new window
    // joined the layout, so it is not the rect from before the switch):
    // on the monitor, not a minimized placement.
    let flight_rect = fixture
      .state
      .stage_manager
      .pending_flights
      .iter()
      .find(|(_, flight)| flight.window_id == flight_window_id)
      .map(|(_, flight)| flight.window_rect.clone())
      .expect(
        "the flight into the card is queued for the switched window",
      );
    println!("automatic switch: flight starts from {flight_rect:?}");
    assert!(
      flight_rect.width() > 0
        && flight_rect.height() > 0
        && working_area.contains_rect(&flight_rect),
      "the flight must start from the window's frame on the stage"
    );

    fixture.sync();
    let report = probe.go();
    println!("automatic switch flight probe: {}", report.trim());
    let (max_width, final_rect) = flight_report(&report);
    assert_eq!(
      max_width,
      working_area.width(),
      "the overlay window must cover the working area while the switched \
       window flies into its card"
    );
    assert_eq!(
      final_rect, strip_rect,
      "the overlay window must shrink back to the strip rect once the \
       flight landed"
    );

    assert_switched_states(fixture, &window_e, flight_window);

    // The strip keeps the group card in its slot and appends the switched
    // window's card after it (a new window entering minimizes without a
    // card leaving); that card shows its captured still, not a
    // placeholder.
    let snapshot = fixture
      .state
      .stage_manager
      .snapshot_of(&fixture.state.root_container, &fixture.config);
    let cards = &snapshot.monitors[0].cards;
    assert_eq!(cards.len(), 2, "the group card and the flight card");
    assert_eq!(
      cards[0].app_keys,
      vec!["placeholder-app".to_string(), "powershell".to_string()]
    );
    assert_eq!(cards[1].app_keys, vec!["flight-app".to_string()]);
    assert_eq!(cards[1].windows[0].window_id, flight_window.id());

    let shot = screenshot(&dir, &fixture.strip_rect);
    let brightness = mean_brightness(
      &shot,
      &placeholder_sample(&fixture.placeholder_card_rect),
    );
    println!("automatic switch second card brightness: {brightness:.1}");
    assert!(
      brightness > 70.0,
      "the switched window's card should show its captured still rather \
       than a placeholder, got brightness {brightness:.1}"
    );
  }

  /// Right after the automatic switch: the new window is a PowerShell
  /// window like window B (its own application) and shares the placeholder
  /// application's group with window D, so both stay visible; only the
  /// flight window (flight-app) is minimized. With live cards that
  /// minimize completes right inside `manage_window`: the window is
  /// cloaked and its WM state is `Minimized`, with no OS minimize
  /// requested or event to wait for, and a minimize event arriving anyway
  /// changes nothing.
  fn assert_became_live_card(
    fixture: &mut Fixture,
    flight_window: &WindowContainer,
  ) {
    let flight_window_id = flight_window.id();

    // The synchronous conversion replaced the tiling container with a
    // minimized non-tiling one (same ID); the handle from before the
    // switch is detached, so the tree is asked for the current one.
    let switched = fixture
      .state
      .container_by_id(flight_window_id)
      .unwrap()
      .as_window_container()
      .unwrap();

    assert_eq!(
      switched.state(),
      WindowState::Minimized,
      "the switched window is minimized at once"
    );
    assert!(
      fixture.state.stage_manager.is_live_card(flight_window_id),
      "the switched window is a live card"
    );
    assert!(
      !switched.is_minimize_pending(Instant::now()),
      "a live card requests no OS minimize"
    );

    for (window, what) in [
      (&fixture.window_b, "own application"),
      (&fixture.window_d, "group application"),
    ] {
      let window: WindowContainer = window.clone().into();
      assert!(
        !fixture.state.stage_manager.is_live_card(window.id()),
        "a window of the entering window's {what} is not minimized"
      );
    }

    let native_flight = NativeWindow::from_handle(fixture.windows.hwnd_d);
    wait_until("the flight window to be cloaked", || {
      native_flight.is_cloaked().unwrap_or(false)
    });
    assert!(
      !native_flight.is_minimized().unwrap(),
      "a live card is natively restored, not minimized"
    );

    // The minimize event the OS would send for a native minimize is a
    // no-op here: the window is a live card already.
    crate::events::handle_window_minimized(
      &native_flight,
      &mut fixture.state,
      &fixture.user_config,
    )
    .unwrap();
    assert!(
      fixture.state.stage_manager.is_live_card(flight_window_id),
      "a minimize event of a live card changes nothing"
    );
  }

  /// After the automatic switch: the switched window is a live card
  /// (minimized in the WM state, cloaked and natively restored), the
  /// entering window stays visible, and so do the windows of its own
  /// application (window B) and of its group (window D).
  fn assert_switched_states(
    fixture: &mut Fixture,
    window_e: &WindowContainer,
    flight_window: &WindowContainer,
  ) {
    let state_of = |fixture: &Fixture, id| {
      fixture
        .state
        .container_by_id(id)
        .unwrap()
        .as_window_container()
        .unwrap()
        .state()
    };

    assert_eq!(
      state_of(fixture, flight_window.id()),
      WindowState::Minimized,
      "the switched window must be minimized"
    );
    assert_eq!(state_of(fixture, window_e.id()), WindowState::Tiling);

    let native_flight = NativeWindow::from_handle(fixture.windows.hwnd_d);
    assert!(
      native_flight.is_cloaked().unwrap(),
      "the switched window is cloaked as a live card"
    );
    assert!(
      !native_flight.is_minimized().unwrap(),
      "a live card is natively restored, not minimized"
    );

    for (id, hwnd, what) in [
      (
        fixture.window_b.id(),
        fixture.windows.hwnd_b,
        "own application",
      ),
      (
        fixture.window_d.id(),
        fixture.windows.hwnd_c,
        "group application",
      ),
    ] {
      assert_eq!(
        state_of(fixture, id),
        WindowState::Tiling,
        "a window of the entering window's {what} stays visible"
      );
      assert!(
        !NativeWindow::from_handle(hwnd)
          .is_minimized()
          .unwrap_or(true),
        "a window of the entering window's {what} must not be minimized \
         natively"
      );
    }
  }

  /// Verifies that shutdown joins within budget, releases the
  /// reservation, destroys the strip window, and stops the helper.
  fn verify_shutdown(fixture: Fixture) {
    let Fixture {
      mut helper,
      windows,
      displayed,
      mut state,
      ..
    } = fixture;

    let dir = helper.dir.clone();
    let working_area = windows.working_area.clone();
    let root = state.root_container.clone();

    let started = Instant::now();
    state.stage_manager.shutdown(&root);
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

    let dir_path = helper.dir.clone();
    drop(state);
    helper.stop();
    println!("helper processes exited");

    // Dropping the helper removes the scratch directory with the
    // screenshots.
    drop(helper);
    assert!(
      !dir_path.exists(),
      "the scratch directory with screenshots should be removed"
    );
  }

  /// End-to-end smoke test of the stage strip runtime on the primary
  /// monitor (ignored: it shows three small test windows on the desktop).
  ///
  /// Drives the real `StageManager` with a mock tree whose displayed
  /// workspace holds the two PowerShell test windows and a visible window
  /// of the placeholder application as live windows, plus a minimized
  /// window that starts minimized and is never live, and verifies that
  /// the strip appears without taking the foreground, captures the live
  /// windows into stills that minimized windows show on their cards,
  /// groups both minimized PowerShell windows into one two-layer app card,
  /// draws the never-live window as a dark placeholder card, emits
  /// `SwitchToCard` / `CloseWindows` with a card's applications and
  /// windows on a card / close-button click, cancels a drag released
  /// inside the strip or on the taskbar, enlarges the overlay window to
  /// the working area and draws the stage outline while the PowerShell
  /// card is dragged out of the strip (`AddToStage`), shows the group card
  /// after applying it, opens the context menu of the grouped card on a
  /// right click, dismisses it with Escape (foreground restored, no
  /// swallowed click), reports `UngroupCard` and `CloseWindows` from its
  /// items, splits the grouped card on ungroup and groups it again, hides
  /// while paused, keeps a cloaked window's card updating (a live card:
  /// cloaked instead of minimized on a WM-initiated minimize, uncloaked at
  /// the landing of its restore flight), draws a window's picture flying
  /// into its card while the overlay covers the working area, defers a
  /// WM-initiated restore of a natively minimized window until its flight
  /// out of the card lands, switches the stage automatically when a new
  /// window appears and switches the other windows into live cards with
  /// flights, keeps a window a live card through an OS-initiated minimize
  /// (cloaked and restored natively without being activated; the follow-up
  /// events change nothing), and shuts down within budget leaving no
  /// helper process or screenshots behind. The OS-initiated minimize runs
  /// last: like any user minimize it detaches its application from its
  /// group, which the automatic switch still needs.
  #[test]
  #[ignore = "shows test windows on the desktop; run explicitly with --ignored"]
  fn stage_runtime_smoke() {
    let _ = tracing_subscriber::fmt()
      .with_test_writer()
      .with_max_level(Level::DEBUG)
      .try_init();

    let mut fixture = start_fixture();

    verify_pictures(&mut fixture);
    verify_card_intents(&mut fixture);
    verify_placeholder_card(&mut fixture);
    verify_input_region(&mut fixture);
    verify_drag_to_stage(&mut fixture);
    verify_add_to_stage_keeps_the_group(&mut fixture);
    verify_context_menu(&mut fixture);
    verify_capture_plan_follows_snapshot(&mut fixture);
    verify_pause(&mut fixture);
    verify_live_card(&mut fixture);
    verify_flight_into_card(&mut fixture);
    let flight_window = verify_deferred_restore(&mut fixture);
    verify_automatic_switch(&mut fixture, &flight_window);
    verify_os_minimized_live_card(&mut fixture);
    verify_shutdown(fixture);
  }
}
