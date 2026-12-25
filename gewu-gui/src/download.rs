//! Short-lived browser file tickets.
//!
//! Browser downloads, previews and streamed uploads cannot carry the WebSocket
//! auth frame, and putting the GUI token in a URL would leak it into history
//! and logs. Instead the authenticated browser socket mints an unguessable,
//! expiring ticket that the HTTP route consumes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use uuid::Uuid;

/// How long a minted download URL stays valid.
const TICKET_TTL: Duration = Duration::from_secs(120);

/// How long a minted preview URL stays valid. Longer than downloads so an open
/// preview window can be reloaded.
const PREVIEW_TTL: Duration = Duration::from_secs(3600);

/// What a ticket may be redeemed for; routes only accept their own kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TicketKind {
    Download,
    Preview,
    Upload,
    Attachment,
}

/// Where a streamed upload lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadKind {
    Workspace,
    Attachment,
}

#[derive(Debug)]
struct Ticket {
    session_id: String,
    path: String,
    kind: TicketKind,
    expires: Instant,
}

/// In-memory ticket store shared by browser sessions and the HTTP routes.
#[derive(Debug, Default)]
pub struct DownloadTickets {
    tickets: Mutex<HashMap<Uuid, Ticket>>,
}

impl DownloadTickets {
    /// Mint a ticket for a workspace-relative path in `session_id`.
    pub fn mint(&self, session_id: String, path: String) -> Uuid {
        self.insert(session_id, path, TicketKind::Download, TICKET_TTL)
    }

    /// Mint a ticket for an HTML preview of `path` in `session_id`.
    pub fn mint_preview(&self, session_id: String, path: String) -> Uuid {
        self.insert(session_id, path, TicketKind::Preview, PREVIEW_TTL)
    }

    /// Mint a single-use ticket for streaming a workspace file upload.
    pub fn mint_upload(&self, session_id: String, name: String) -> Uuid {
        self.insert(session_id, name, TicketKind::Upload, TICKET_TTL)
    }

    /// Mint a single-use ticket for streaming a session attachment upload.
    pub fn mint_attachment(&self, session_id: String, name: String) -> Uuid {
        self.insert(session_id, name, TicketKind::Attachment, TICKET_TTL)
    }

    /// Look up a live download ticket, returning `(session_id, path)`.
    pub fn get(&self, id: &Uuid) -> Option<(String, String)> {
        self.lookup(id, TicketKind::Download)
    }

    /// Look up a live preview ticket, returning `(session_id, path)`.
    pub fn get_preview(&self, id: &Uuid) -> Option<(String, String)> {
        self.lookup(id, TicketKind::Preview)
    }

    /// Consume a live upload ticket, returning its destination, session and
    /// sanitized name. Upload tickets are single-use.
    pub fn take_upload(&self, id: &Uuid) -> Option<(UploadKind, String, String)> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        tickets.retain(|_, ticket| ticket.expires > now);
        let kind = match tickets.get(id)?.kind {
            TicketKind::Upload => UploadKind::Workspace,
            TicketKind::Attachment => UploadKind::Attachment,
            TicketKind::Download | TicketKind::Preview => return None,
        };
        let ticket = tickets.remove(id)?;
        Some((kind, ticket.session_id, ticket.path))
    }

    fn insert(&self, session_id: String, path: String, kind: TicketKind, ttl: Duration) -> Uuid {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        tickets.retain(|_, ticket| ticket.expires > now);
        let id = Uuid::new_v4();
        tickets.insert(
            id,
            Ticket {
                session_id,
                path,
                kind,
                expires: now + ttl,
            },
        );
        id
    }

    fn lookup(&self, id: &Uuid, kind: TicketKind) -> Option<(String, String)> {
        let now = Instant::now();
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        tickets.retain(|_, ticket| ticket.expires > now);
        tickets
            .get(id)
            .filter(|ticket| ticket.kind == kind)
            .map(|ticket| (ticket.session_id.clone(), ticket.path.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_tickets_resolve_to_their_target() {
        let tickets = DownloadTickets::default();
        let id = tickets.mint("s1".into(), "src/main.rs".into());
        assert_eq!(
            tickets.get(&id),
            Some(("s1".to_string(), "src/main.rs".to_string()))
        );
    }

    #[test]
    fn unknown_tickets_are_rejected() {
        let tickets = DownloadTickets::default();
        assert_eq!(tickets.get(&Uuid::new_v4()), None);
        assert_eq!(tickets.get_preview(&Uuid::new_v4()), None);
    }

    #[test]
    fn preview_tickets_resolve_to_their_target() {
        let tickets = DownloadTickets::default();
        let id = tickets.mint_preview("s1".into(), "docs/a.html".into());
        assert_eq!(
            tickets.get_preview(&id),
            Some(("s1".to_string(), "docs/a.html".to_string()))
        );
    }

    #[test]
    fn tickets_do_not_cross_route_kinds() {
        let tickets = DownloadTickets::default();
        let download = tickets.mint("s1".into(), "src/main.rs".into());
        let preview = tickets.mint_preview("s1".into(), "docs/a.html".into());
        let upload = tickets.mint_upload("s1".into(), "clip.mp4".into());
        let attachment = tickets.mint_attachment("s1".into(), "clip.mp4".into());
        assert_eq!(tickets.get_preview(&download), None);
        assert_eq!(tickets.get(&preview), None);
        assert_eq!(tickets.take_upload(&download), None);
        assert_eq!(tickets.take_upload(&preview), None);
        assert_eq!(tickets.get(&upload), None);
        assert_eq!(tickets.get_preview(&attachment), None);
    }

    #[test]
    fn upload_tickets_are_single_use_and_keep_their_kind() {
        let tickets = DownloadTickets::default();
        let upload = tickets.mint_upload("s1".into(), "notes.bin".into());
        let attachment = tickets.mint_attachment("s1".into(), "shot.png".into());
        assert_eq!(
            tickets.take_upload(&upload),
            Some((
                UploadKind::Workspace,
                "s1".to_string(),
                "notes.bin".to_string()
            ))
        );
        assert_eq!(tickets.take_upload(&upload), None);
        assert_eq!(
            tickets.take_upload(&attachment),
            Some((
                UploadKind::Attachment,
                "s1".to_string(),
                "shot.png".to_string()
            ))
        );
        assert_eq!(tickets.take_upload(&attachment), None);
    }

    #[test]
    fn expired_tickets_are_rejected() {
        let tickets = DownloadTickets::default();
        let id = tickets.mint("s1".into(), "src/main.rs".into());
        let preview = tickets.mint_preview("s1".into(), "docs/a.html".into());
        {
            let mut live = tickets.tickets.lock().unwrap();
            live.get_mut(&id).unwrap().expires = Instant::now() - Duration::from_secs(1);
            live.get_mut(&preview).unwrap().expires = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(tickets.get(&id), None);
        assert_eq!(tickets.get_preview(&preview), None);
    }
}
