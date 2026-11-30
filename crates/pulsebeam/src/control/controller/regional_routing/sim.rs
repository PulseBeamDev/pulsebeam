use pulsebeam_proto::state::track::Kind;

use crate::sim_metrics::regional_permit::{self, Entry, Replacement};

use super::{Link, Member, VecDeque, frames::Frame, media_read};

type Inbox = VecDeque<(Link, Box<[u8]>)>;

pub(super) fn pop_inbox(local: Member, inbox: &mut Inbox) -> Option<(Link, Box<[u8]>)> {
    let (link, frame) = inbox.front()?;
    let held = regional_permit::observe(local.node, boot(link.member), |probe| {
        if let Some(entry) = probe.entry {
            return matches_entry(link, frame, entry);
        }
        let Some(Frame::Reply(id, body)) = Frame::decode(frame) else {
            return false;
        };
        let Some(row) = media_read::Reply::decode(body)
            .and_then(|reply| reply.page)
            .and_then(|page| page.row)
        else {
            return false;
        };
        if row.permit.is_empty()
            || !row.descriptor().is_some_and(|track| {
                track.publication_id == probe.publication
                    && matches!(track.kind, Some(Kind::Data(_)))
            })
        {
            return false;
        }
        probe.capture(Entry {
            stream: link.stream,
            reply: id,
        });
        true
    })
    .unwrap_or(false);
    if held {
        // Leave the existing entry in place while permitting other work to drain.
        inbox.remove(1)
    } else {
        inbox.pop_front()
    }
}

pub(super) fn before_replacement(local: Member, old: Member, inbox: &Inbox) -> bool {
    regional_permit::observe(local.node, boot(old), |probe| {
        contains(inbox, old, probe.entry)
    })
    .unwrap_or(false)
}

pub(super) fn after_replacement(
    local: Member,
    old: Member,
    successor: Member,
    inbox: &Inbox,
    pending_before: bool,
) {
    regional_permit::observe(local.node, boot(old), |probe| {
        probe.complete(Replacement {
            successor: boot(successor),
            pending_before,
            pending_after: contains(inbox, old, probe.entry),
        });
    });
}

fn boot(member: Member) -> regional_permit::Boot {
    (member.node, member.generation)
}

fn contains(inbox: &Inbox, old: Member, entry: Option<Entry>) -> bool {
    entry.is_some_and(|entry| {
        inbox
            .iter()
            .any(|(link, frame)| link.member == old && matches_entry(link, frame, entry))
    })
}

fn matches_entry(link: &Link, frame: &[u8], entry: Entry) -> bool {
    link.stream == entry.stream
        && matches!(Frame::decode(frame), Some(Frame::Reply(id, _)) if id == entry.reply)
}
