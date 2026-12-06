pub mod api;
mod tui;
mod util;

use fathom_protocol::{ActorId, RoomId};

pub use api::{FathomClient, wait_for_server};
pub use tui::run_tui;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub server_url: String,
    pub token: String,
    pub actor_id: ActorId,
    pub room_id: Option<RoomId>,
}
