//! Sending a message, and answering one. The work returns a value and says
//! nothing about how to present it.

use anyhow::Result;
use tp_core::Addressability;
use tp_db::Db;

/// Whether an outgoing message is asking for something back.
///
/// Open, not a closed enum. The three named variants are floonet's own
/// vocabulary for one agent addressing another; an event from elsewhere (a
/// build failed, a review submitted) passes through under its own name rather
/// than being forced into `Note`, which would discard the type at the last
/// place it is known. A registry of permitted types would make every new
/// sender a change to this repository, which is the coupling an open envelope
/// exists to avoid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Asks for something. The receiver should answer; the sender should stop
    /// and wait for it.
    Ask,
    /// Tells the receiver something. Still wakes them, since a status update
    /// that arrives hours late is not much of an update, but the receiver is
    /// told that no reply is expected.
    Note,
    /// Answers a message. Addressed from the original rather than by hand, so
    /// it cannot be misrouted the way an `ask` can.
    Reply,
    /// A type floonet did not define, carried verbatim.
    Other(String),
}

impl Kind {
    pub fn as_str(&self) -> &str {
        match self {
            Kind::Ask => "ask",
            Kind::Note => "note",
            Kind::Reply => "reply",
            Kind::Other(s) => s,
        }
    }

    /// Round-trips `as_str`. Unknown is not an error; the envelope is open.
    pub fn parse(s: &str) -> Self {
        match s {
            "ask" => Kind::Ask,
            "note" => Kind::Note,
            "reply" => Kind::Reply,
            other => Kind::Other(other.to_string()),
        }
    }

    /// Does the sender have grounds to wait for an answer?
    ///
    /// Behaviour keys on this rather than on the string, so an unknown type
    /// gets a defined answer. No is the default: an external event usually has
    /// no return address, and a session must not wait for a reply that cannot
    /// exist.
    pub fn expects_reply(&self) -> bool {
        matches!(self, Kind::Ask)
    }

    /// Does this interrupt the receiver? Everything does, including unknown
    /// types: an event that waits silently for someone to run `fl inbox` might
    /// as well not have been sent.
    pub fn wakes(&self) -> bool {
        true
    }
}

/// What a send actually did. Every field is a fact; not one is a sentence.
#[derive(Debug, Clone)]
pub struct Sent {
    pub message_id: String,
    /// The segment the message was stored against, not necessarily the address
    /// the caller supplied: a conversation address resolves to whichever
    /// segment it currently answers on.
    pub target: String,
    /// Absent when this caller could not be identified, which means the target
    /// cannot reply however long anyone waits.
    pub from: Option<String>,
    pub kind: Kind,
    /// Whether anything is currently expected to drain this mailbox. Kept as
    /// the classification rather than a bool: "nobody is reading it" and "this
    /// is not an address floonet knows" call for different advice.
    pub addressability: Addressability,
}

impl Sent {
    /// Whether anything is currently reading the mailbox this went to. One half
    /// of `answerable`, exposed so a caller that distinguishes "nobody is
    /// listening" from "no way back" does not re-derive it from
    /// `addressability`.
    pub fn deliverable(&self) -> bool {
        matches!(self.addressability, Addressability::Registered)
    }

    /// Whether an answer can arrive at all: something has to be reading the
    /// mailbox and there has to be a way back.
    pub fn answerable(&self) -> bool {
        self.from.is_some() && self.deliverable()
    }
}

/// Refuse a stated sender in the HTTP clients' namespace (`<machine>/http/<name>`).
///
/// That address means "this came through the MCP-over-HTTP endpoint with that
/// client's bearer token", and a recipient (or a signer acting for the owner)
/// may trust a message for it. Anything that can run `fl` could otherwise
/// claim it with `--from-session`. Only the HTTP endpoint, whose address comes
/// from the token, sends as one: `send_as_http_client` and `reply_as`.
fn refuse_http_sender(from: Option<&str>) -> Result<()> {
    if let Some(f) = from {
        if f.split('/').nth(1) == Some(tp_db::reach::HTTP_RUNTIME) {
            anyhow::bail!(
                "{f} is an MCP-over-HTTP client's address, and only a request carrying that \
                 client's bearer token may send as it. A local sender cannot claim it. \
                 Nothing was sent."
            );
        }
    }
    Ok(())
}

/// Enqueue a message. Does not wake anything: waking is a separate concern
/// with its own rate limiting, and a caller may legitimately want neither.
pub fn send(
    db: &Db,
    machine_id: &str,
    address: &str,
    message: &str,
    kind: Kind,
    from: Option<String>,
) -> Result<Sent> {
    refuse_http_sender(from.as_deref())?;
    send_checked(db, machine_id, address, message, kind, from)
}

/// `send` for the MCP-over-HTTP endpoint, stamped with the address its bearer
/// token is bound to. The only way a message gets an `http/*` sender.
pub fn send_as_http_client(
    db: &Db,
    machine_id: &str,
    client_address: &str,
    address: &str,
    message: &str,
    kind: Kind,
) -> Result<Sent> {
    send_checked(
        db,
        machine_id,
        address,
        message,
        kind,
        Some(client_address.to_string()),
    )
}

fn send_checked(
    db: &Db,
    machine_id: &str,
    address: &str,
    message: &str,
    kind: Kind,
    from: Option<String>,
) -> Result<Sent> {
    // Before anything is written: a malformed address can never become valid,
    // and enqueueing one is how a message gets lost with no trace of failure.
    crate::validate_address(address)?;

    // A conversation address resolves to whichever segment it currently answers
    // on; a session id passes through unchanged.
    let target = tp_reach::address_to_session(db.conn(), address)?;
    if let Some(f) = from.as_deref() {
        if is_own_session(db, f, &target)? {
            anyhow::bail!(
                "{address} is your own address — this session, or another segment of \
                 your own conversation — so the message would land in your own inbox. \
                 Address the session you mean to reach; your id is only the return \
                 address. Nothing was sent."
            );
        }
    }
    store(db, machine_id, &target, message, kind, from, None)
}

/// Whether `target` is the sender itself: the same session, or a session of
/// the same conversation (an older segment signing, a newer one addressed).
///
/// Never the intent. Claude Code's own session listing warns that "a message
/// to it would be a message to yourself"; floonet accepted one, reported
/// success, and the request a session meant for another sat in its own inbox.
fn is_own_session(db: &Db, from: &str, target: &str) -> Result<bool> {
    // A sender floonet cannot resolve is not provably this session; the
    // message goes ahead rather than being refused on a guess.
    let Ok(sender) = tp_reach::address_to_session(db.conn(), from) else {
        return Ok(false);
    };
    if sender == target {
        return Ok(true);
    }
    let conversation = |s: &str| tp_db::reach::conversation_of(db.conn(), s);
    Ok(matches!(
        (conversation(&sender)?, conversation(target)?),
        (Some(a), Some(b)) if a == b
    ))
}

/// Answer a message, addressed from the original.
///
/// The stored return address is whatever the sender was called when it sent.
/// By the time a reply is written it may name a conversation that must be
/// resolved to its current segment, so it is resolved again here.
pub fn reply(
    db: &Db,
    machine_id: &str,
    message_id: &str,
    message: &str,
    from: Option<String>,
) -> Result<Sent> {
    refuse_http_sender(from.as_deref())?;
    reply_checked(db, machine_id, message_id, message, from)
}

fn reply_checked(
    db: &Db,
    machine_id: &str,
    message_id: &str,
    message: &str,
    from: Option<String>,
) -> Result<Sent> {
    let original = tp_reach::get_by_prefix(db.conn(), message_id)?;
    let Some(to) = original.from_session.clone() else {
        anyhow::bail!(
            "message {} carries no return address, so it cannot be replied to \
             (it was sent by a caller that didn't identify itself — see `fl ask --from-session`). \
             To reach that machine anyway, find a live session with `fl live` and use `fl ask`.",
            &original.id[..8]
        );
    };
    let target = tp_reach::address_to_session(db.conn(), &to)?;
    store(
        db,
        machine_id,
        &target,
        message,
        Kind::Reply,
        from,
        Some(original.id),
    )
}

/// `reply` for a caller with one fixed address: the original must be in that
/// caller's own mailbox, and the answer is stamped from it.
pub fn reply_as(
    db: &Db,
    machine_id: &str,
    session: &str,
    message_id: &str,
    message: &str,
) -> Result<Sent> {
    let id = crate::inbox::owned_message(db, session, message_id)?.id;
    reply_checked(db, machine_id, &id, message, Some(session.to_string()))
}

/// The half `send` and `reply` share once each has decided where it is going.
fn store(
    db: &Db,
    machine_id: &str,
    target: &str,
    message: &str,
    kind: Kind,
    from: Option<String>,
    reply_to: Option<String>,
) -> Result<Sent> {
    let msg = tp_reach::enqueue(
        db.conn(),
        target,
        from.as_deref(),
        machine_id,
        kind.as_str(),
        message,
        reply_to.as_deref(),
    )?;
    Ok(Sent {
        message_id: msg.id,
        addressability: crate::app::addressability_of(db, machine_id, target)?,
        target: target.to_string(),
        from,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db
    }

    /// A send reports facts and leaves their meaning to the caller.
    #[test]
    fn a_send_reports_what_it_did_without_deciding_what_it_means() {
        let db = db();
        let sent = send(
            &db,
            "m1",
            "m1/claude_code/nobody",
            "hi",
            Kind::Ask,
            Some("m1/claude_code/me".into()),
        )
        .unwrap();
        assert_eq!(sent.kind, Kind::Ask);
        assert_eq!(
            sent.addressability,
            Addressability::Unknown {
                transcript_readable: false
            }
        );
        assert!(
            !sent.answerable(),
            "a return address is not enough — something must be reading the mailbox"
        );
    }

    /// A reply follows the original's return address, and links the two.
    #[test]
    fn a_reply_is_addressed_from_the_message_it_answers() {
        let db = db();
        let first = send(
            &db,
            "m1",
            "m1/claude_code/them",
            "question",
            Kind::Ask,
            Some("m1/claude_code/me".into()),
        )
        .unwrap();
        let answer = reply(&db, "m1", &first.message_id, "answer", None).unwrap();
        assert_eq!(answer.kind, Kind::Reply);
        assert_eq!(
            answer.target, "m1/claude_code/me",
            "a reply goes back to whoever sent the original, never to a hand-written address"
        );
    }

    /// Refusing is the whole value: a message with no way home cannot be
    /// answered, and saying so beats storing an answer nobody receives.
    #[test]
    fn a_message_with_no_return_address_cannot_be_replied_to() {
        let db = db();
        let anon = send(&db, "m1", "m1/claude_code/them", "anon", Kind::Ask, None).unwrap();
        let err = reply(&db, "m1", &anon.message_id, "answer", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no return address"), "{err}");
    }

    /// `reply_as` is `reply` for a caller with one fixed address: the original
    /// must be in that caller's own mailbox, and the answer is stamped from it.
    #[test]
    fn reply_as_answers_only_messages_addressed_to_the_caller() {
        let db = db();
        let ask = send(
            &db,
            "m1",
            "m1/http/client",
            "question",
            Kind::Ask,
            Some("m1/claude_code/them".into()),
        )
        .unwrap();
        let sent = reply_as(&db, "m1", "m1/http/client", &ask.message_id[..8], "answer").unwrap();
        assert_eq!(sent.target, "m1/claude_code/them");
        assert_eq!(sent.from.as_deref(), Some("m1/http/client"));

        let err = reply_as(&db, "m1", "m1/http/other", &ask.message_id, "x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no message"), "{err}");
    }
}
