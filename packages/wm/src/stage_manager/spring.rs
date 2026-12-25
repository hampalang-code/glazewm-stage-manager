/// Duration (in seconds) of the spring used when piles shift position.
pub const SHIFT_DURATION_SECS: f32 = 0.42;

/// Damping ratio of the spring used when piles shift position.
///
/// Slightly underdamped, giving piles a subtle overshoot of roughly
/// `e^(-pi * zeta / sqrt(1 - zeta^2))` ≈ 0.5% of the distance.
pub const SHIFT_ZETA: f32 = 0.86;

/// Duration (in seconds) of the spring used when piles appear or leave.
pub const APPEAR_DURATION_SECS: f32 = 0.3;

/// Damping ratio of the spring used when piles appear or leave.
///
/// Critically damped, so appearing and leaving piles never overshoot
/// their target.
pub const APPEAR_ZETA: f32 = 1.0;

/// Fraction of the total distance within which the spring counts as
/// settled.
const SETTLE_THRESHOLD: f32 = 0.02;

/// Solution `x` of `e^(-x) * (1 + x) = SETTLE_THRESHOLD`.
///
/// Used as `omega * duration` for the critically damped closed form so
/// that its 2% settling time equals the duration. (The underdamped
/// envelope settles at `zeta * omega * t = 4`, i.e. `e^-4 ≈ 1.8%`, but
/// the critically damped `(1 + x)` factor shifts the settling point to
/// `x ≈ 5.834`.)
const CRITICAL_SETTLE_SOLUTION: f32 = 5.834;

/// Closed-form damped spring for animating a value from `from` to
/// `target`.
///
/// The natural frequency is chosen so that the 2% settling time equals
/// `duration`.
#[derive(Clone, Copy, Debug)]
pub struct Spring {
  from: f32,
  target: f32,
  duration: f32,
  zeta: f32,
}

impl Spring {
  /// Creates a spring animating from `from` to `target`.
  ///
  /// `duration` is the 2% settling time in seconds; `zeta` is the
  /// damping ratio (1.0 = critically damped, below 1 = underdamped).
  pub fn new(from: f32, target: f32, duration: f32, zeta: f32) -> Self {
    Self {
      from,
      target,
      duration,
      zeta,
    }
  }

  /// Value of the spring at the given time (in seconds).
  ///
  /// Negative times are treated as 0.
  pub fn value_at(&self, t: f32) -> f32 {
    let t = t.max(0.0);

    let distance = self.from - self.target;

    let offset = if self.zeta < 1.0 {
      // Underdamped closed form.
      let omega = 4.0 / (self.zeta * self.duration);
      let damped_omega = omega * (1.0 - self.zeta * self.zeta).sqrt();

      let envelope = (-self.zeta * omega * t).exp();
      let decayed = (damped_omega * t).cos()
        + (self.zeta * omega / damped_omega) * (damped_omega * t).sin();

      distance * envelope * decayed
    } else {
      // Critically damped closed form.
      let omega = CRITICAL_SETTLE_SOLUTION / self.duration;

      distance * (-omega * t).exp() * (1.0 + omega * t)
    };

    self.target + offset
  }

  /// Whether the spring is within 2% of the total distance to its
  /// target at the given time (in seconds).
  pub fn is_settled(&self, t: f32) -> bool {
    let total_distance = (self.target - self.from).abs();

    (self.value_at(t) - self.target).abs()
      <= SETTLE_THRESHOLD * total_distance
  }
}

#[cfg(test)]
mod tests {
  use crate::stage_manager::spring::{
    Spring, APPEAR_DURATION_SECS, APPEAR_ZETA, SHIFT_DURATION_SECS,
    SHIFT_ZETA,
  };

  #[test]
  fn spring_value_at_zero_is_start() {
    let spring = Spring::new(0.0, 100.0, SHIFT_DURATION_SECS, SHIFT_ZETA);

    assert_eq!(spring.value_at(0.0), 0.0);
  }

  #[test]
  fn negative_time_is_treated_as_zero() {
    let spring = Spring::new(0.0, 100.0, SHIFT_DURATION_SECS, SHIFT_ZETA);

    assert_eq!(spring.value_at(-0.5), spring.value_at(0.0));
    assert_eq!(spring.value_at(-0.5), 0.0);
  }

  #[test]
  fn critically_damped_spring_never_crosses_target() {
    let spring =
      Spring::new(0.0, 100.0, APPEAR_DURATION_SECS, APPEAR_ZETA);

    let never_crosses = [0.05, 0.1, 0.15, 0.2, 0.25, 0.3]
      .iter()
      .all(|t| spring.value_at(*t) < 100.0);

    assert!(never_crosses);
  }

  /// Hand-worked example: with omega = 5.834 / 0.3, the value at the
  /// duration is 100 - 100 * e^(-5.834) * 6.834 = 100 - 100 * 0.0029264
  /// * 6.834 = 98.0, i.e. within 2% of the distance.
  #[test]
  fn critically_damped_spring_settles_within_two_percent_at_duration() {
    let spring =
      Spring::new(0.0, 100.0, APPEAR_DURATION_SECS, APPEAR_ZETA);

    assert!(spring.is_settled(APPEAR_DURATION_SECS));
    assert!(spring.value_at(APPEAR_DURATION_SECS) >= 98.0);
  }

  /// Hand-worked example (shift preset, 0 -> 100): the peak overshoot is
  /// `e^(-pi * 0.86 / sqrt(1 - 0.86^2))` ≈ 0.50% of the distance,
  /// reached at `pi / omega_d = 0.5559` s. At t = 0.556 the value is
  /// ≈ 100.50.
  #[test]
  fn shift_spring_overshoots_about_half_a_percent() {
    let spring = Spring::new(0.0, 100.0, SHIFT_DURATION_SECS, SHIFT_ZETA);

    let value = spring.value_at(0.556);

    assert!(value > 100.3, "no overshoot: {value}");
    assert!(value < 100.7, "overshoot too large: {value}");
  }

  /// Hand-worked example (shift preset, 0 -> 100): at the duration
  /// (0.42 s) the value is ≈ 100.83 (within the 2% threshold of 2.0);
  /// at 0.3 s it is ≈ 91.1 (outside the threshold).
  #[test]
  fn shift_spring_settles_at_duration_and_not_before() {
    let spring = Spring::new(0.0, 100.0, SHIFT_DURATION_SECS, SHIFT_ZETA);

    assert!(spring.is_settled(SHIFT_DURATION_SECS));
    assert!(!spring.is_settled(0.3));
  }
}
