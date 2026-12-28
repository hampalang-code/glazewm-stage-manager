//! In-memory application groups of the stage manager.
//!
//! A group is a set of applications that share one card in the strip. The
//! groups live only in memory ([`AppGroups`] is held by
//! [`StageManager`](super::StageManager)) until they are explicitly
//! ungrouped.

use std::collections::HashSet;

/// Applications grouped into shared cards.
///
/// Every group is a sorted list of application keys (`process_name`) with
/// at least two entries, and no application is in more than one group.
/// Applications that are in no group are singletons: they form a card of
/// their own.
///
/// The type keeps its invariants by construction: a merge that would
/// leave a single application alone produces no group.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppGroups {
  /// Groups of application keys, each sorted.
  groups: Vec<Vec<String>>,
}

impl AppGroups {
  /// Creates an empty set of groups.
  pub fn new() -> Self {
    Self { groups: Vec::new() }
  }

  /// Groups the applications of `a` and `b` into one group.
  ///
  /// Every existing group that contains any key of `a` or `b` is merged
  /// into the new group as well, so groups never overlap and the
  /// operation is idempotent. The merged group is sorted. A merge that
  /// ends up with fewer than two applications leaves no group.
  pub fn group(&mut self, a: &[String], b: &[String]) {
    let mut merged: Vec<String> =
      a.iter().chain(b).cloned().collect::<Vec<_>>();

    let mut index = 0;

    while index < self.groups.len() {
      let touches =
        self.groups[index].iter().any(|key| merged.contains(key));

      if touches {
        merged.extend(self.groups.remove(index));
      } else {
        index += 1;
      }
    }

    merged.sort();
    merged.dedup();

    if merged.len() >= 2 {
      self.groups.push(merged);
    }
  }

  /// Ungroups the applications in `keys`: each is removed from its group,
  /// and a group left with fewer than two applications is dropped.
  pub fn ungroup(&mut self, keys: &[String]) {
    for group in &mut self.groups {
      group.retain(|key| !keys.contains(key));
    }

    self.groups.retain(|group| group.len() >= 2);
  }

  /// Forgets every application that is not in `live`, and drops groups
  /// left with fewer than two applications.
  pub fn prune(&mut self, live: &HashSet<String>) {
    for group in &mut self.groups {
      group.retain(|key| live.contains(key));
    }

    self.groups.retain(|group| group.len() >= 2);
  }

  /// Group that contains `key`, sorted, or `None` when the application is
  /// not grouped.
  pub fn group_of(&self, key: &str) -> Option<&[String]> {
    self
      .groups
      .iter()
      .find(|group| group.iter().any(|k| k == key))
      .map(Vec::as_slice)
  }

  /// All groups.
  ///
  /// Only for tests; snapshots are built through `group_of`.
  #[cfg(test)]
  pub(super) fn groups(&self) -> &[Vec<String>] {
    &self.groups
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use super::AppGroups;

  /// Builds a key list from string literals.
  fn keys(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
  }

  /// Builds a key set from string literals.
  fn key_set(values: &[&str]) -> HashSet<String> {
    values.iter().map(ToString::to_string).collect()
  }

  /// Builds groups from string literals.
  fn literal_groups(values: &[&[&str]]) -> Vec<Vec<String>> {
    values.iter().map(|group| keys(group)).collect()
  }

  #[test]
  fn group_merges_overlapping_groups() {
    let mut groups = AppGroups::new();

    groups.group(&keys(&["a"]), &keys(&["b"]));
    assert_eq!(groups.groups(), literal_groups(&[&["a", "b"]]).as_slice());

    groups.group(&keys(&["c"]), &keys(&["d"]));
    assert_eq!(
      groups.groups(),
      literal_groups(&[&["a", "b"], &["c", "d"]]).as_slice()
    );

    // Bridging two groups merges both, sorted.
    groups.group(&keys(&["b"]), &keys(&["c"]));
    assert_eq!(
      groups.groups(),
      literal_groups(&[&["a", "b", "c", "d"]]).as_slice()
    );

    // Grouping an already grouped app again is idempotent.
    groups.group(&keys(&["a"]), &keys(&["b"]));
    assert_eq!(
      groups.groups(),
      literal_groups(&[&["a", "b", "c", "d"]]).as_slice()
    );

    // Grouping with a whole existing group absorbs it.
    groups.group(&keys(&["e"]), &keys(&["a", "b"]));
    assert_eq!(
      groups.groups(),
      literal_groups(&[&["a", "b", "c", "d", "e"]]).as_slice()
    );
  }

  /// A merge of one application with itself leaves no group behind.
  #[test]
  fn group_of_a_single_app_leaves_no_group() {
    let mut groups = AppGroups::new();

    groups.group(&keys(&["a"]), &keys(&["a"]));
    assert_eq!(groups.groups(), &[] as &[Vec<String>]);
  }

  /// Ungrouping removes every app of the card; a group that keeps at
  /// least two apps stays.
  #[test]
  fn ungroup_splits_all_apps_of_the_card() {
    let mut groups = AppGroups::new();
    groups.group(&keys(&["a", "b", "c"]), &keys(&["d"]));

    groups.ungroup(&keys(&["a"]));
    assert_eq!(
      groups.groups(),
      literal_groups(&[&["b", "c", "d"]]).as_slice()
    );

    groups.ungroup(&keys(&["b", "c", "d"]));
    assert_eq!(groups.groups(), &[] as &[Vec<String>]);
  }

  /// Pruning drops apps that are gone and groups left with one app.
  #[test]
  fn prune_drops_missing_apps_and_singletons() {
    let mut groups = AppGroups::new();
    groups.group(&keys(&["a"]), &keys(&["b"]));
    groups.group(&keys(&["c"]), &keys(&["d"]));

    groups.prune(&key_set(&["a", "b", "c", "x"]));

    assert_eq!(groups.groups(), literal_groups(&[&["a", "b"]]).as_slice());
  }

  #[test]
  fn group_of_finds_the_group_of_an_app() {
    let mut groups = AppGroups::new();
    groups.group(&keys(&["b"]), &keys(&["a"]));

    assert_eq!(groups.group_of("a"), Some(keys(&["a", "b"]).as_slice()));
    assert_eq!(groups.group_of("z"), None);
  }
}
