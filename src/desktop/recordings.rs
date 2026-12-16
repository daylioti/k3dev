//! The Recordings view's state: the cluster's recordings, the selected one's
//! report, and a comparison of two.

use crate::recording::report::Comparison;
use crate::recording::store::Headline;
use crate::recording::{Recording, Report, Status};

#[derive(Default)]
pub struct RecordingsState {
    /// The cluster's recordings, newest first
    pub items: Vec<Recording>,
    pub selected: Option<String>,
    pub report: Option<(String, Report)>,
    pub comparison: Option<Comparison>,
    /// *Compare with…* is waiting for the base to be picked from the list
    pub picking_base: bool,
    /// The name for the next recording
    pub name: String,
    /// A start, stop or delete in flight
    pub busy: bool,
    pub(crate) listing: bool,
}

impl RecordingsState {
    /// Take the store's list (oldest first). Returns the selected
    /// recording's id when its report needs (re)loading: the selection
    /// changed, it is still recording or has ended since, or it hasn't
    /// loaded yet.
    pub fn set_items(&mut self, mut list: Vec<Recording>) -> Option<String> {
        list.reverse();
        self.items = list;
        let before = self.selected.clone();
        if self.selected_recording().is_none() {
            self.selected = self.items.first().map(|r| r.meta.id.clone());
        }
        let selected = self.selected_recording()?;
        let status = selected.status();
        let id = selected.meta.id.clone();
        let changed = before.as_ref() != Some(&id);
        let loaded = self.selected_report().is_some_and(|r| r.status == status);
        (changed || status.is_active() || !loaded).then_some(id)
    }

    /// What the list shows of each recording; the view repaints when it
    /// changes
    pub fn fingerprint(&self) -> Vec<(String, Status, Option<Headline>)> {
        self.items
            .iter()
            .map(|r| (r.meta.id.clone(), r.status(), r.meta.summary.clone()))
            .collect()
    }

    pub fn selected_recording(&self) -> Option<&Recording> {
        let id = self.selected.as_ref()?;
        self.items.iter().find(|r| &r.meta.id == id)
    }

    /// The newest running recording
    pub fn active(&self) -> Option<&Recording> {
        // Newest first, so the first running one is the newest
        self.items.iter().find(|r| r.status().is_active())
    }

    /// The selected recording's report, once loaded
    pub fn selected_report(&self) -> Option<&Report> {
        self.report
            .as_ref()
            .filter(|(id, _)| self.selected.as_ref() == Some(id))
            .map(|(_, r)| r)
    }

    /// Select by id; true when the selection changed
    pub fn select(&mut self, id: &str) -> bool {
        if self.selected.as_deref() == Some(id) {
            return false;
        }
        self.selected = Some(id.to_string());
        self.comparison = None;
        true
    }

    /// The id `delta` rows from the selection, if there is one
    pub fn step(&self, delta: isize) -> Option<String> {
        let current = self
            .selected
            .as_ref()
            .and_then(|id| self.items.iter().position(|r| &r.meta.id == id))
            .unwrap_or(0);
        let next = current
            .saturating_add_signed(delta)
            .min(self.items.len().saturating_sub(1));
        self.items.get(next).map(|r| r.meta.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::store::tests::{meta, temp_root};

    fn recording(root: &std::path::Path, name: &str, status: Status) -> Recording {
        let mut m = meta(Some(name));
        m.status = status;
        if status.is_active() {
            m.pid = Some(std::process::id());
        }
        let rec = Recording::create_in(root, m).unwrap();
        if status.is_active() {
            // This test stands in for the recorder, lock held to the end
            std::mem::forget(rec.hold_lock().unwrap());
        }
        rec
    }

    #[test]
    fn newest_is_selected_and_its_report_requested() {
        let root = temp_root("desk-select");
        let old = recording(&root, "old", Status::Done);
        let new = recording(&root, "new", Status::Done);
        let mut s = RecordingsState::default();
        assert_eq!(
            s.set_items(vec![old.clone(), new.clone()]),
            Some(new.meta.id.clone())
        );
        assert_eq!(s.items[0].meta.id, new.meta.id);
        // Loaded and finished: nothing to reload on the next listing
        s.report = Some((new.meta.id.clone(), new_report()));
        assert_eq!(s.set_items(vec![old.clone(), new.clone()]), None);
        // A selection that disappears falls back to the newest
        s.select(&old.meta.id);
        assert_eq!(s.set_items(vec![new.clone()]), Some(new.meta.id.clone()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_recording_that_ended_is_loaded_once_more() {
        let root = temp_root("desk-ended");
        let rec = recording(&root, "load", Status::Done);
        let id = rec.meta.id.clone();
        let mut live = rec.meta.clone();
        live.status = Status::Recording;
        let mut s = RecordingsState::default();
        s.set_items(vec![rec.clone()]);
        s.report = Some((id.clone(), crate::recording::report::build(&live, &[])));
        assert_eq!(s.set_items(vec![rec.clone()]), Some(id.clone()));
        s.report = Some((id, crate::recording::report::build(&rec.meta, &[])));
        assert_eq!(s.set_items(vec![rec]), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn running_recording_reloads_every_listing_and_is_active() {
        let root = temp_root("desk-live");
        let done = recording(&root, "done", Status::Done);
        let live = recording(&root, "live", Status::Recording);
        let mut s = RecordingsState::default();
        s.set_items(vec![done.clone(), live.clone()]);
        s.report = Some((live.meta.id.clone(), new_report()));
        assert_eq!(
            s.set_items(vec![done.clone(), live.clone()]),
            Some(live.meta.id.clone())
        );
        assert_eq!(s.active().map(|r| r.meta.id.clone()), Some(live.meta.id));
        s.set_items(vec![done]);
        assert!(s.active().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fingerprint_follows_status_and_summary() {
        let root = temp_root("desk-fp");
        let mut rec = recording(&root, "a", Status::Recording);
        let mut s = RecordingsState::default();
        s.set_items(vec![rec.clone()]);
        let before = s.fingerprint();
        s.set_items(vec![rec.clone()]);
        assert_eq!(s.fingerprint(), before);
        rec.meta.summary = Some(crate::recording::store::Headline {
            duration_secs: 2.0,
            cpu_avg: 0.5,
            mem_max: 1,
        });
        s.set_items(vec![rec.clone()]);
        assert_ne!(s.fingerprint(), before);
        let with_summary = s.fingerprint();
        rec.meta.status = Status::Done;
        s.set_items(vec![rec]);
        assert_ne!(s.fingerprint(), with_summary);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn new_report() -> Report {
        let mut m = meta(None);
        m.status = Status::Done;
        crate::recording::report::build(&m, &[])
    }
}
