//! The watched state of a broadcast's slots and renditions.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use moq_ext_sources::{ByPtr, Error, SlotState, send_if_changed};
use tokio::sync::watch;

/// Whether one rendition is encoding.
///
/// Two `Failed` states are equal only when they hold the same error, as
/// [`ByPtr`] says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RenditionState {
    /// Advertised, but nobody is watching, so nothing is encoded.
    #[default]
    Idle,
    /// Somebody is watching, and this encoder is running.
    Encoding {
        /// The encoder backend, such as `openh264` or `vaapi`.
        encoder: String,
    },
    /// The encoder failed, and so did its fallback if there was one.
    Failed(ByPtr<Error>),
}

/// The state of both slots of a broadcast, and of every rendition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishStatus {
    /// The video slot.
    pub video: SlotState,
    /// The audio slot.
    pub audio: SlotState,
    /// The state of each rendition, video and audio alike, keyed by track name.
    pub renditions: BTreeMap<String, RenditionState>,
    /// Whether the audio is muted, as `LocalBroadcast::set_audio_muted` set it.
    pub audio_muted: bool,
}

/// Which slot a report is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Medium {
    /// The video slot.
    Video,
    /// The audio slot.
    Audio,
}

/// The owner of each slot.
#[derive(Debug, Default)]
struct Owners {
    video: Owner,
    audio: Owner,
}

/// The task generation that owns a slot, with its rendition names.
#[derive(Debug, Default)]
struct Owner {
    generation: u64,
    names: Vec<String>,
}

impl Owners {
    /// Returns the owner of `medium`.
    fn get_mut(&mut self, medium: Medium) -> &mut Owner {
        match medium {
            Medium::Video => &mut self.video,
            Medium::Audio => &mut self.audio,
        }
    }
}

impl PublishStatus {
    /// Returns the state of the slot of `medium`.
    fn slot(&mut self, medium: Medium) -> &mut SlotState {
        match medium {
            Medium::Video => &mut self.video,
            Medium::Audio => &mut self.audio,
        }
    }
}

/// The broadcast's status, written only by the task that owns each slot.
///
/// A replaced publish task can still be finishing when its replacement starts.
/// Every write goes through a [`Reporter`] that carries its task's generation.
/// The write is dropped unless that generation still owns the slot. The owners'
/// lock is held across the check and the write, so the two are atomic.
#[derive(Debug, Clone, Default)]
pub(crate) struct StatusCell {
    owners: Arc<Mutex<Owners>>,
    status: watch::Sender<PublishStatus>,
}

impl StatusCell {
    /// Returns a receiver of the status.
    pub(crate) fn subscribe(&self) -> watch::Receiver<PublishStatus> {
        self.status.subscribe()
    }

    /// Returns the current status.
    #[cfg(test)]
    fn get(&self) -> PublishStatus {
        self.status.borrow().clone()
    }

    /// Hands `medium` to the task of `generation` and returns its reporter.
    ///
    /// The renditions of the previous owner are removed.
    pub(crate) fn begin(&self, medium: Medium, generation: u64, names: &[String]) -> Reporter {
        let mut owners = self.owners.lock().expect("poisoned");
        let previous = std::mem::replace(
            owners.get_mut(medium),
            Owner {
                generation,
                names: names.to_vec(),
            },
        );
        send_if_changed(&self.status, |status| {
            for name in &previous.names {
                status.renditions.remove(name);
            }
            *status.slot(medium) = SlotState::Starting;
            for name in names {
                status.renditions.insert(name.clone(), RenditionState::Idle);
            }
        });
        Reporter {
            cell: self.clone(),
            medium,
            generation,
        }
    }

    /// Turns `medium` off if the task of `generation` still owns it.
    pub(crate) fn clear(&self, medium: Medium, generation: u64) {
        let mut owners = self.owners.lock().expect("poisoned");
        let owner = owners.get_mut(medium);
        if owner.generation != generation {
            return;
        }
        let names = std::mem::take(&mut owner.names);
        send_if_changed(&self.status, |status| {
            for name in &names {
                status.renditions.remove(name);
            }
            *status.slot(medium) = SlotState::Off;
        });
    }

    /// Shows `medium` as failed with `err`, and takes it from its task.
    ///
    /// For a slot with no task to report: a later report from the task that
    /// owned it is dropped. The slot falls back to generation 0, which no
    /// task has, since a slot's generations count from 1.
    #[cfg(feature = "file")]
    pub(crate) fn fail(&self, medium: Medium, err: ByPtr<Error>) {
        let mut owners = self.owners.lock().expect("poisoned");
        let owner = std::mem::take(owners.get_mut(medium));
        send_if_changed(&self.status, |status| {
            for name in &owner.names {
                status.renditions.remove(name);
            }
            *status.slot(medium) = SlotState::Failed(err);
        });
    }

    /// Sets whether the audio is muted, whichever task owns the slot.
    pub(crate) fn set_audio_muted(&self, muted: bool) {
        send_if_changed(&self.status, |status| status.audio_muted = muted);
    }

    /// Applies `f` to the status if the task of `generation` still owns `medium`.
    fn write(&self, medium: Medium, generation: u64, f: impl FnOnce(&mut PublishStatus)) {
        let mut owners = self.owners.lock().expect("poisoned");
        if owners.get_mut(medium).generation != generation {
            return;
        }
        send_if_changed(&self.status, f);
    }
}

/// A slot task's writer of its own state into a [`StatusCell`].
#[derive(Debug, Clone)]
pub(crate) struct Reporter {
    cell: StatusCell,
    medium: Medium,
    generation: u64,
}

impl Reporter {
    /// Sets the slot's state.
    pub(crate) fn slot(&self, state: SlotState) {
        let medium = self.medium;
        self.cell.write(medium, self.generation, |status| {
            *status.slot(medium) = state;
        });
    }

    /// Sets one rendition's state.
    pub(crate) fn rendition(&self, name: &str, state: RenditionState) {
        self.cell.write(self.medium, self.generation, |status| {
            status.renditions.insert(name.to_string(), state);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A replaced task still finishing cannot overwrite its replacement's state.
    #[test]
    fn a_replaced_task_cannot_write() {
        let cell = StatusCell::default();
        let old = cell.begin(Medium::Video, 1, &names(&["video"]));
        let new = cell.begin(Medium::Video, 2, &names(&["video"]));
        new.slot(SlotState::Running);
        old.slot(SlotState::Ended);
        old.rendition(
            "video",
            RenditionState::Encoding {
                encoder: "stale".into(),
            },
        );
        let status = cell.get();
        assert_eq!(status.video, SlotState::Running);
        assert_eq!(status.renditions["video"], RenditionState::Idle);
    }

    #[test]
    fn a_new_task_replaces_the_old_renditions_only_for_its_medium() {
        let cell = StatusCell::default();
        let _audio = cell.begin(Medium::Audio, 1, &names(&["opus"]));
        let _video = cell.begin(Medium::Video, 1, &names(&["360p", "720p"]));
        let _video = cell.begin(Medium::Video, 2, &names(&["1080p"]));
        let status = cell.get();
        let listed: Vec<&str> = status.renditions.keys().map(String::as_str).collect();
        assert_eq!(listed, ["1080p", "opus"]);
        assert_eq!(status.video, SlotState::Starting);
    }

    #[test]
    fn clearing_turns_the_slot_off() {
        let cell = StatusCell::default();
        let video = names(&["video"]);
        let reporter = cell.begin(Medium::Video, 1, &video);
        reporter.slot(SlotState::Running);
        cell.clear(Medium::Video, 1);
        let status = cell.get();
        assert_eq!(status.video, SlotState::Off);
        assert!(status.renditions.is_empty());
    }

    /// A slot failed without a task takes the slot from the task that had it.
    #[cfg(feature = "file")]
    #[test]
    fn a_failed_slot_drops_its_old_task_reports() {
        let cell = StatusCell::default();
        let old = cell.begin(Medium::Audio, 1, &names(&["opus"]));
        let err = ByPtr::new(n0_error::e!(Error::Closed));
        cell.fail(Medium::Audio, err.clone());
        old.slot(SlotState::Running);
        let status = cell.get();
        assert_eq!(status.audio, SlotState::Failed(err));
        assert!(status.renditions.is_empty());
    }

    #[test]
    fn failures_compare_by_identity() {
        let err = ByPtr::new(n0_error::e!(Error::Closed));
        assert_eq!(SlotState::Failed(err.clone()), SlotState::Failed(err));
        assert_ne!(
            SlotState::Failed(ByPtr::new(n0_error::e!(Error::Closed))),
            SlotState::Failed(ByPtr::new(n0_error::e!(Error::Closed)))
        );
    }

    #[test]
    fn the_watcher_sees_each_change() {
        let cell = StatusCell::default();
        let mut status = cell.subscribe();
        let reporter = cell.begin(Medium::Audio, 1, &names(&["opus"]));
        assert!(status.has_changed().expect("alive"));
        assert_eq!(status.borrow_and_update().audio, SlotState::Starting);
        reporter.slot(SlotState::Running);
        assert!(status.has_changed().expect("alive"));
        assert_eq!(status.borrow_and_update().audio, SlotState::Running);
        reporter.slot(SlotState::Running);
        assert!(
            !status.has_changed().expect("alive"),
            "a repeat woke the receiver"
        );
    }
}
