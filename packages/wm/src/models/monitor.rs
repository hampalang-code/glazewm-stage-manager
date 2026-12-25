use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{ContainerDto, MonitorDto, StripSide};
use wm_platform::{Display, Rect};

use crate::{
  impl_common_getters, impl_container_debug,
  models::{
    Container, DirectionContainer, NativeMonitorProperties,
    TilingContainer, WindowContainer, Workspace,
  },
  stage_manager::StripReservation,
  traits::{CommonGetters, PositionGetters},
};

#[derive(Clone)]
pub struct Monitor(Rc<RefCell<MonitorInner>>);

struct MonitorInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  native: Display,
  native_properties: NativeMonitorProperties,
  strip_reservation: Option<StripReservation>,
}

impl Monitor {
  pub fn new(
    native_display: Display,
    native_properties: NativeMonitorProperties,
  ) -> Self {
    let monitor = MonitorInner {
      id: Uuid::new_v4(),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      native: native_display,
      native_properties,
      strip_reservation: None,
    };

    Self(Rc::new(RefCell::new(monitor)))
  }

  pub fn native(&self) -> Display {
    self.0.borrow().native.clone()
  }

  pub fn set_native(&self, native: Display) {
    self.0.borrow_mut().native = native;
  }

  pub fn native_properties(&self) -> NativeMonitorProperties {
    self.0.borrow().native_properties.clone()
  }

  /// Sets or clears the width reserved by the stage manager strip on this
  /// monitor.
  ///
  /// The reserved width is subtracted from the monitor's working area for
  /// all layout calculations (see `reserved_working_area`).
  pub fn set_strip_reservation(
    &self,
    strip_reservation: Option<StripReservation>,
  ) {
    self.0.borrow_mut().strip_reservation = strip_reservation;
  }

  /// Working area of the monitor minus the stage manager strip
  /// reservation.
  ///
  /// This is the area available for laying out tiled windows; all
  /// workspace rect calculations derive from it.
  pub fn reserved_working_area(&self) -> Rect {
    let working_area = self.native_properties().working_area;

    match self.0.borrow().strip_reservation {
      None => working_area,
      Some(reservation) => match reservation.side {
        StripSide::Left => Rect::from_ltrb(
          working_area.left + reservation.width,
          working_area.top,
          working_area.right,
          working_area.bottom,
        ),
        StripSide::Right => Rect::from_ltrb(
          working_area.left,
          working_area.top,
          working_area.right - reservation.width,
          working_area.bottom,
        ),
      },
    }
  }

  pub fn set_native_properties(
    &self,
    native_properties: NativeMonitorProperties,
  ) {
    self.0.borrow_mut().native_properties = native_properties;
  }

  pub fn displayed_workspace(&self) -> Option<Workspace> {
    self
      .child_focus_order()
      .next()
      .and_then(|child| child.as_workspace().cloned())
  }

  pub fn workspaces(&self) -> Vec<Workspace> {
    self
      .children()
      .into_iter()
      .filter_map(|container| container.as_workspace().cloned())
      .collect()
  }

  /// Whether there is a difference in DPI between this monitor and the
  /// parent monitor of another container.
  pub fn has_dpi_difference(
    &self,
    other: &Container,
  ) -> anyhow::Result<bool> {
    let dpi = self.native_properties().dpi;

    let other_dpi = other
      .monitor()
      .map(|monitor| monitor.native_properties().dpi)
      .context("Failed to get DPI of other monitor.")?;

    Ok(dpi != other_dpi)
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;
    let children = self
      .children()
      .iter()
      .map(CommonGetters::to_dto)
      .try_collect()?;

    Ok(ContainerDto::Monitor(MonitorDto {
      id: self.id(),
      parent_id: self.parent().map(|parent| parent.id()),
      children,
      child_focus_order: self.0.borrow().child_focus_order.clone().into(),
      has_focus: self.has_focus(None),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      dpi: self.native_properties().dpi,
      scale_factor: self.native_properties().scale_factor,
      #[cfg(target_os = "windows")]
      handle: Some(self.native_properties().handle),
      #[cfg(not(target_os = "windows"))]
      handle: None,
      device_name: self.native_properties().device_name,
      #[cfg(target_os = "windows")]
      device_path: self.native_properties().device_path,
      #[cfg(not(target_os = "windows"))]
      device_path: None,
      #[cfg(target_os = "windows")]
      hardware_id: self.native_properties().hardware_id,
      #[cfg(not(target_os = "windows"))]
      hardware_id: None,
      working_rect: self.native_properties().working_area,
    }))
  }
}

impl_container_debug!(Monitor);
impl_common_getters!(Monitor);

impl PositionGetters for Monitor {
  fn to_rect(&self) -> anyhow::Result<Rect> {
    Ok(self.0.borrow().native_properties.bounds.clone())
  }
}

impl std::fmt::Display for Monitor {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "Monitor(device_name={})",
      self.native_properties().device_name,
    )
  }
}

#[cfg(test)]
mod tests {
  use wm_common::StripSide;
  use wm_platform::Rect;

  use crate::{
    models::{Monitor, Workspace},
    stage_manager::StripReservation,
    traits::PositionGetters,
  };

  /// Mock monitor with default bounds (0, 0, 1680, 1050) and working
  /// area (0, 0, 1680, 1000).
  fn monitor_with_workspace() -> (Monitor, Workspace) {
    let workspace = Workspace::mock().name("1".to_string()).call();

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    (monitor, workspace)
  }

  #[test]
  fn left_reservation_shifts_workspace_rect() {
    let (monitor, workspace) = monitor_with_workspace();

    monitor.set_strip_reservation(Some(StripReservation {
      side: StripSide::Left,
      width: 100,
    }));

    assert_eq!(
      workspace.to_rect().unwrap(),
      Rect::from_ltrb(100, 0, 1680, 1000)
    );
  }

  #[test]
  fn right_reservation_shifts_max_workspace_rect() {
    let (monitor, workspace) = monitor_with_workspace();

    monitor.set_strip_reservation(Some(StripReservation {
      side: StripSide::Right,
      width: 100,
    }));

    assert_eq!(
      workspace.max_workspace_rect().unwrap(),
      Rect::from_ltrb(0, 0, 1580, 1000)
    );
  }

  #[test]
  fn clearing_reservation_restores_workspace_rect() {
    let (monitor, workspace) = monitor_with_workspace();

    monitor.set_strip_reservation(Some(StripReservation {
      side: StripSide::Left,
      width: 100,
    }));
    monitor.set_strip_reservation(None);

    assert_eq!(
      workspace.to_rect().unwrap(),
      Rect::from_ltrb(0, 0, 1680, 1000)
    );
  }
}
