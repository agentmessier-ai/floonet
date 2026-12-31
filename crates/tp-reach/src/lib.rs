pub mod delivery;
pub mod discover;
pub mod mailbox;
mod pane;
pub mod resolve;
pub mod terminal;
pub mod wake;

pub use delivery::{attempt_wake, wakes_to_repeat, DeliveryOutcome, WAKE_COALESCE_MS};
pub use discover::{bind_woken_pane, reconcile, scan_all, ScannedProcess, SCAN_INTERVAL_SECS};
pub use mailbox::{
    ack, enqueue, get_by_prefix, history, inbox, mark_read, pending, record_wake, wakeable,
    Message, MAX_DELIVER,
};
pub use resolve::{
    address_to_session, conversation_address, conversations_of_pane, is_conversation_address,
};
pub use resolve::{heartbeat, sweep_declared, PRESENCE_EVICT_AFTER_MS, PRESENCE_TTL_MS};
// `DeliveryChannel` appears in `Target::Channel`'s signature; a caller that
// cannot name it cannot construct or match the variant.
pub use pane::Hold;
pub use resolve::{
    own_session, own_session_as, register, resolve, resolve_tty, session_of_process, unregister,
    Asking, DeliveryChannel, OwnSession, Target,
};
pub use wake::{type_raw, wake, Caller, WakeText, CONTROL_STRING};
