//! The editor's **selection**: an ordered set of entity ids, the last one *active*.
//!
//! Every editor works the same way here, so we copy the conventions people already know
//! (Unity, Blender, file managers):
//!
//! | input                     | effect                                                   |
//! |---------------------------|----------------------------------------------------------|
//! | click                     | select only that entity                                  |
//! | Ctrl+click                | toggle it (add or remove), keep the rest                 |
//! | Shift+click (hierarchy)   | the *range* from the anchor to it, in list order         |
//! | Shift+click (viewport)    | add it (a 3D view has no "list order" to make a range in)|
//! | drag a box (viewport)     | select what is inside; Shift/Ctrl adds                   |
//!
//! **Active** entity = the one clicked last. It decides what single-entity things act
//! on (the gizmo's orientation, "focus", the pivot "Active"). **Anchor** = where a Shift
//! range starts: the last entity clicked *without* Shift, so Shift-clicking further rows
//! grows and shrinks one range instead of chaining ranges.
//!
//! Ids, not `lg_ecs::Entity` handles: ids survive undo (a deleted entity comes back with
//! the same id) and the selection is shared with MCP tools, which only know ids.

/// How a click changes the selection (from the keyboard modifiers held).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickMode {
    /// Plain click: only this.
    Replace,
    /// Ctrl (Cmd on macOS): add or remove this one.
    Toggle,
    /// Shift in the viewport: add this one.
    Add,
    /// Shift in a list: everything between the anchor and this one.
    Range,
}

impl ClickMode {
    /// The mode for a click with these modifiers. `in_list`: Shift makes a range (the
    /// hierarchy) instead of adding (the viewport).
    #[must_use]
    pub fn from_modifiers(m: egui::Modifiers, in_list: bool) -> Self {
        if m.command {
            ClickMode::Toggle
        } else if m.shift {
            if in_list {
                ClickMode::Range
            } else {
                ClickMode::Add
            }
        } else {
            ClickMode::Replace
        }
    }
}

/// An ordered set of selected entity ids; see the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    ids: Vec<u64>,
    anchor: Option<u64>,
}

impl Selection {
    /// Every selected id, in selection order (the active one last).
    #[must_use]
    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    /// The active entity: the one selected last.
    #[must_use]
    pub fn active(&self) -> Option<u64> {
        self.ids.last().copied()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    #[must_use]
    pub fn contains(&self, id: u64) -> bool {
        self.ids.contains(&id)
    }

    /// The selection with the active entity first (what "pivot: active" and the group
    /// commands want: `transform_entities` with `pivot: first`).
    #[must_use]
    pub fn active_first(&self) -> Vec<u64> {
        let mut v = self.ids.clone();
        if let Some(a) = v.pop() {
            v.insert(0, a);
        }
        v
    }

    /// Select exactly `id` (or nothing).
    pub fn set_only(&mut self, id: Option<u64>) {
        self.ids.clear();
        self.ids.extend(id);
        self.anchor = id;
    }

    /// Select exactly these (the last one active).
    pub fn set(&mut self, ids: impl IntoIterator<Item = u64>) {
        self.ids.clear();
        for id in ids {
            if !self.ids.contains(&id) {
                self.ids.push(id);
            }
        }
        self.anchor = self.active();
    }

    /// Add `id` (it becomes active; already selected: it just becomes active).
    pub fn add(&mut self, id: u64) {
        self.ids.retain(|x| *x != id);
        self.ids.push(id);
        self.anchor = Some(id);
    }

    /// Add or remove `id`.
    pub fn toggle(&mut self, id: u64) {
        if self.contains(id) {
            self.ids.retain(|x| *x != id);
        } else {
            self.ids.push(id);
        }
        self.anchor = Some(id);
    }

    /// Remove `id` (e.g. it was deleted).
    pub fn remove(&mut self, id: u64) {
        self.ids.retain(|x| *x != id);
        if self.anchor == Some(id) {
            self.anchor = self.active();
        }
    }

    /// Keep only the ids for which `keep` says yes.
    pub fn retain(&mut self, mut keep: impl FnMut(u64) -> bool) {
        self.ids.retain(|id| keep(*id));
        if self.anchor.is_some_and(|a| !self.ids.contains(&a)) {
            self.anchor = self.active();
        }
    }

    /// Everything between the anchor and `id` in `order` (the hierarchy's rows), `id`
    /// active. Without an anchor in `order`, just `id`. The anchor stays, so the next
    /// Shift+click changes the same range.
    pub fn range(&mut self, order: &[u64], id: u64) {
        let anchor = self.anchor;
        let (Some(a), Some(b)) = (
            anchor.and_then(|a| order.iter().position(|x| *x == a)),
            order.iter().position(|x| *x == id),
        ) else {
            self.set_only(Some(id));
            return;
        };
        let (lo, hi) = (a.min(b), a.max(b));
        let mut ids: Vec<u64> = order[lo..=hi]
            .iter()
            .copied()
            .filter(|x| *x != id)
            .collect();
        ids.push(id);
        self.ids = ids;
        self.anchor = anchor;
    }

    /// Apply one click on `id` (`None`: on empty space). `order`: the list's row order
    /// for [`ClickMode::Range`].
    pub fn click(&mut self, id: Option<u64>, mode: ClickMode, order: &[u64]) {
        match (id, mode) {
            (None, ClickMode::Replace) => self.set_only(None),
            // Ctrl/Shift+click on nothing keeps the selection (a missed click must not
            // throw away a carefully built multi-selection).
            (None, _) => {}
            (Some(id), ClickMode::Replace) => self.set_only(Some(id)),
            (Some(id), ClickMode::Toggle) => self.toggle(id),
            (Some(id), ClickMode::Add) => self.add(id),
            (Some(id), ClickMode::Range) => self.range(order, id),
        }
    }

    /// A box selection: `ids` replace the selection, or are added (`additive`).
    pub fn boxed(&mut self, ids: &[u64], additive: bool) {
        if !additive {
            self.ids.clear();
        }
        for id in ids {
            if !self.ids.contains(id) {
                self.ids.push(*id);
            }
        }
        self.anchor = self.active();
    }
}

/// Entities whose screen position falls inside the box `a`..`b` (screen points, any two
/// opposite corners). `points`: each entity id with where it is on screen (`None`: behind
/// the camera). A box selection picks what you *see* inside the rectangle; the position
/// is the center of the entity's outline box (or its origin, for lights and markers).
#[must_use]
pub fn inside_box(
    points: impl IntoIterator<Item = (u64, Option<lg_math::Vec2>)>,
    a: lg_math::Vec2,
    b: lg_math::Vec2,
) -> Vec<u64> {
    let (lo, hi) = (a.min(b), a.max(b));
    let mut out: Vec<u64> = points
        .into_iter()
        .filter_map(|(id, p)| {
            let p = p?;
            (p.x >= lo.x && p.x <= hi.x && p.y >= lo.y && p.y <= hi.y).then_some(id)
        })
        .collect();
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_math::Vec2;

    #[test]
    fn click_toggle_and_add() {
        let mut s = Selection::default();
        s.click(Some(3), ClickMode::Replace, &[]);
        assert_eq!(s.ids(), [3]);
        s.click(Some(5), ClickMode::Toggle, &[]);
        s.click(Some(7), ClickMode::Add, &[]);
        assert_eq!(s.ids(), [3, 5, 7]);
        assert_eq!(s.active(), Some(7));
        // Toggle off, toggle on again: it becomes active.
        s.click(Some(3), ClickMode::Toggle, &[]);
        assert_eq!(s.ids(), [5, 7]);
        s.click(Some(3), ClickMode::Toggle, &[]);
        assert_eq!(s.active(), Some(3));
        // Adding an already selected one makes it active, no duplicate.
        s.click(Some(5), ClickMode::Add, &[]);
        assert_eq!(s.ids(), [7, 3, 5]);
        assert_eq!(s.active_first(), [5, 7, 3]);
        // A missed Ctrl-click keeps everything; a missed plain click clears.
        s.click(None, ClickMode::Toggle, &[]);
        assert_eq!(s.len(), 3);
        s.click(None, ClickMode::Replace, &[]);
        assert!(s.is_empty());
    }

    #[test]
    fn shift_ranges_grow_and_shrink_from_the_anchor() {
        let order = [10, 20, 30, 40, 50];
        let mut s = Selection::default();
        s.click(Some(20), ClickMode::Replace, &order);
        s.click(Some(40), ClickMode::Range, &order);
        assert_eq!(s.ids(), [20, 30, 40]);
        assert_eq!(s.active(), Some(40));
        // The anchor stays at 20: Shift+click above it flips the range.
        s.click(Some(10), ClickMode::Range, &order);
        assert_eq!(s.ids(), [20, 10]);
        // Ctrl+click moves the anchor.
        s.click(Some(50), ClickMode::Toggle, &order);
        s.click(Some(30), ClickMode::Range, &order);
        assert_eq!(s.ids(), [40, 50, 30]);
        // No anchor in the list (filtered away): just the row.
        let mut fresh = Selection::default();
        fresh.click(Some(30), ClickMode::Range, &order);
        assert_eq!(fresh.ids(), [30]);
    }

    #[test]
    fn removing_and_retaining_fix_the_anchor() {
        let mut s = Selection::default();
        s.set([1, 2, 3]);
        s.remove(3);
        assert_eq!(s.active(), Some(2));
        s.retain(|id| id != 2);
        assert_eq!(s.ids(), [1]);
        s.click(Some(1), ClickMode::Range, &[1, 2]);
        assert_eq!(s.ids(), [1]);
    }

    #[test]
    fn modifiers_pick_the_mode() {
        let ctrl = egui::Modifiers::COMMAND;
        let shift = egui::Modifiers::SHIFT;
        assert_eq!(
            ClickMode::from_modifiers(egui::Modifiers::NONE, true),
            ClickMode::Replace
        );
        assert_eq!(ClickMode::from_modifiers(ctrl, false), ClickMode::Toggle);
        assert_eq!(ClickMode::from_modifiers(shift, true), ClickMode::Range);
        assert_eq!(ClickMode::from_modifiers(shift, false), ClickMode::Add);
    }

    #[test]
    fn box_selection() {
        let pts = [
            (1, Some(Vec2::new(10.0, 10.0))),
            (2, Some(Vec2::new(50.0, 80.0))),
            (3, None),
            (4, Some(Vec2::new(200.0, 10.0))),
        ];
        // Corners in any order.
        let hit = inside_box(pts, Vec2::new(60.0, 90.0), Vec2::new(0.0, 0.0));
        assert_eq!(hit, [1, 2]);
        let mut s = Selection::default();
        s.set_only(Some(4));
        s.boxed(&hit, true);
        assert_eq!(s.ids(), [4, 1, 2]);
        s.boxed(&hit, false);
        assert_eq!(s.ids(), [1, 2]);
    }
}
