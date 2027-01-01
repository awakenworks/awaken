//! Live streaming events, committed-truth folding, and transcript read types.
//!
//! Re-exports the canonical `awaken-agent-contract` event & history types so
//! embedded SDK callers do not need to depend on `awaken-agent-contract`
//! directly for standard streaming and history replay.

pub use awaken_agent_contract::agent::content::ContentBlock;
pub use awaken_agent_contract::agent::message::{Message, Role};
pub use awaken_agent_contract::agent::run::Id as RunId;
pub use awaken_agent_contract::agent::thread::Id as ThreadId;
pub use awaken_agent_contract::event::{AgentEvent, Delta, Fact, fold_messages, terminal};
pub use awaken_agent_contract::stream::event::Event as StreamEvent;
pub use awaken_agent_contract::stream::sink::{Error as StreamSinkError, Sink as StreamSink};
pub use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
