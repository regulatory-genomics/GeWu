//! Open views shared by every browser connected to this GUI.
//!
//! The GUI is authoritative for the set of open views: a connection publishes
//! the resulting set after it opens, closes, or deletes a view, and every other
//! connection reconciles its workspace against that set. Each browser keeps its
//! own focused tab, drafts, and scroll position; only the set is shared.
//!
//! The set survives a GUI restart under `~/.gewu/gui-views.json`, keyed by the
//! upstream endpoint so two GUIs talking to different servers do not overwrite
//! each other. Blank views (`session_id: None`) are per-window drafts and never
//! enter the shared set.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::{debug, warn};

use crate::protocol::OpenView;
use crate::workspace::MAX_OPEN_VIEWS;

const FILE: &str = "gui-views.json";
const VERSION: u32 = 1;

#[derive(Debug, Default, Deserialize, Serialize)]
struct StoredViews {
    #[serde(default)]
    version: u32,
    /// Endpoint label -> the open views remembered for it. An entry that is
    /// present but empty is a known set with no views open, which is different
    /// from an endpoint that was never seen.
    #[serde(default)]
    endpoints: BTreeMap<String, Vec<OpenView>>,
}

#[derive(Debug, Default)]
struct Inner {
    views: Vec<OpenView>,
    initialized: bool,
    rev: u64,
}

/// The open-view set every browser connected to this GUI shares.
#[derive(Debug)]
pub struct SharedViews {
    endpoint: String,
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
    tx: broadcast::Sender<u64>,
}

impl SharedViews {
    /// Load the persisted set for `endpoint`, or start empty when no file is
    /// readable yet. The first connection then seeds it from its remembered
    /// views.
    pub fn load(endpoint: impl Into<String>) -> Self {
        Self::at(default_path(), endpoint)
    }

    /// A set that is never written to disk. Tests and embedders use this.
    #[cfg(test)]
    pub fn ephemeral(endpoint: impl Into<String>) -> Self {
        Self::at(None, endpoint)
    }

    /// Load from `path` instead of the home directory.
    pub(crate) fn at(path: Option<PathBuf>, endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        let stored = path
            .as_deref()
            .and_then(read_stored)
            .and_then(|stored| stored.endpoints.get(&endpoint).cloned());
        let inner = match stored {
            Some(views) => Inner {
                views: normalize(views),
                initialized: true,
                rev: 1,
            },
            None => Inner::default(),
        };
        Self {
            endpoint,
            path,
            inner: Mutex::new(inner),
            tx: broadcast::channel(16).0,
        }
    }

    /// Wake other connections when the set changes.
    pub fn subscribe(&self) -> broadcast::Receiver<u64> {
        self.tx.subscribe()
    }

    /// The current revision and open views.
    pub fn snapshot(&self) -> (u64, Vec<OpenView>) {
        let inner = self.lock();
        (inner.rev, inner.views.clone())
    }

    /// Number of shared views, used to enforce [`MAX_OPEN_VIEWS`] across
    /// browsers rather than per window.
    pub fn len(&self) -> usize {
        self.lock().views.len()
    }

    /// Replace the shared set. Returns the new revision, unchanged when the
    /// set already matched: publishing is idempotent so a repeated report does
    /// not wake every other browser or rewrite the file.
    pub fn publish(&self, views: Vec<OpenView>) -> u64 {
        let views = normalize(views);
        let rev = {
            let mut inner = self.lock();
            let first = !inner.initialized;
            inner.initialized = true;
            if !first && inner.views == views {
                return inner.rev;
            }
            inner.views = views;
            inner.rev += 1;
            inner.rev
        };
        self.persist();
        let _ = self.tx.send(rev);
        rev
    }

    /// Adopt `views` only while no set is known yet, so the first browser
    /// after a fresh start restores what its window remembered.
    pub fn seed(&self, views: Vec<OpenView>) -> Option<u64> {
        if self.lock().initialized {
            return None;
        }
        Some(self.publish(views))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while publishing must not take the shared set down with it.
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn persist(&self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let views = self.lock().views.clone();
        let mut stored = read_stored(path).unwrap_or_default();
        stored.version = VERSION;
        stored.endpoints.insert(self.endpoint.clone(), views);
        if let Err(error) = write_stored(path, &stored) {
            warn!(
                "could not remember open views in {}: {error}",
                path.display()
            );
        }
    }
}

fn default_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".gewu").join(FILE))
}

/// One entry per `(parent, session, workspace)`, blanks dropped, capped at
/// [`MAX_OPEN_VIEWS`] in first-seen order.
fn normalize(views: Vec<OpenView>) -> Vec<OpenView> {
    let mut kept: Vec<OpenView> = Vec::new();
    for view in views {
        if view.session_id.is_none() || view.local {
            continue;
        }
        if kept.iter().any(|known| known.matches(&view)) {
            continue;
        }
        if kept.len() >= MAX_OPEN_VIEWS {
            warn!("dropping open view beyond the {MAX_OPEN_VIEWS} limit");
            break;
        }
        kept.push(view);
    }
    kept
}

fn read_stored(path: &Path) -> Option<StoredViews> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            debug!("could not read {}: {error}", path.display());
            return None;
        }
    };
    match serde_json::from_str(&text) {
        Ok(stored) => Some(stored),
        Err(error) => {
            warn!("ignoring unreadable {}: {error}", path.display());
            None
        }
    }
}

/// Write beside the target and rename, so a crash never leaves a half file
/// that loses every remembered view.
fn write_stored(path: &Path, stored: &StoredViews) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_vec(stored).map_err(std::io::Error::other)?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, text)?;
    fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(session: &str, workspace: &str) -> OpenView {
        OpenView {
            session_id: Some(session.to_string()),
            workspace: workspace.to_string(),
            parent_session_id: None,
            local: false,
        }
    }

    fn child(owner: &str, session: &str) -> OpenView {
        OpenView {
            session_id: Some(session.to_string()),
            workspace: "cwd".to_string(),
            parent_session_id: Some(owner.to_string()),
            local: false,
        }
    }

    fn temp_path() -> PathBuf {
        std::env::temp_dir()
            .join(format!("gewu-views-{}", uuid::Uuid::new_v4()))
            .join(FILE)
    }

    #[test]
    fn publishing_bumps_the_revision_and_notifies_subscribers() {
        let shared = SharedViews::ephemeral("cwd");
        let mut rx = shared.subscribe();
        assert_eq!(shared.publish(vec![view("a", "cwd")]), 1);
        assert_eq!(rx.try_recv().unwrap(), 1);
        // The same set again is not a change.
        assert_eq!(shared.publish(vec![view("a", "cwd")]), 1);
        assert!(rx.try_recv().is_err());
        assert_eq!(shared.publish(vec![view("b", "cwd")]), 2);
        assert_eq!(rx.try_recv().unwrap(), 2);
    }

    #[test]
    fn normalization_drops_blanks_and_duplicates() {
        let shared = SharedViews::ephemeral("cwd");
        shared.publish(vec![
            view("a", "cwd"),
            view("a", "cwd"),
            OpenView {
                session_id: None,
                workspace: "cwd".into(),
                parent_session_id: None,
                local: true,
            },
            child("a", "a"),
        ]);
        let (_, views) = shared.snapshot();
        assert_eq!(views, vec![view("a", "cwd"), child("a", "a")]);
    }

    #[test]
    fn seed_only_applies_before_a_set_is_known() {
        let shared = SharedViews::ephemeral("cwd");
        assert_eq!(shared.seed(vec![view("a", "cwd")]), Some(1));
        assert_eq!(shared.seed(vec![view("b", "cwd")]), None);
        assert_eq!(shared.snapshot().1, vec![view("a", "cwd")]);
    }

    #[test]
    fn a_persisted_set_is_restored_and_kept_per_endpoint() {
        let path = temp_path();
        let first = SharedViews::at(Some(path.clone()), "127.0.0.1:8421");
        first.publish(vec![view("a", "cwd")]);
        let other = SharedViews::at(Some(path.clone()), "127.0.0.1:9999");
        other.publish(vec![view("z", "cwd")]);

        let restored = SharedViews::at(Some(path.clone()), "127.0.0.1:8421");
        assert_eq!(restored.snapshot().1, vec![view("a", "cwd")]);
        let restored_other = SharedViews::at(Some(path.clone()), "127.0.0.1:9999");
        assert_eq!(restored_other.snapshot().1, vec![view("z", "cwd")]);
        // An endpoint never seen before is uninitialized, so it can be seeded.
        let fresh = SharedViews::at(Some(path), "127.0.0.1:7000");
        assert_eq!(fresh.seed(vec![view("new", "cwd")]), Some(1));
    }

    #[test]
    fn an_unreadable_file_starts_empty_instead_of_failing() {
        let path = temp_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{not json").unwrap();
        let shared = SharedViews::at(Some(path), "cwd");
        assert_eq!(shared.snapshot(), (0, Vec::new()));
        assert!(shared.seed(vec![view("a", "cwd")]).is_some());
    }
}
