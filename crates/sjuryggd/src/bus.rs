//! Where a D-Bus peer is: the session bus, the system bus, or a private bus of the tests.

use sjurygg_dbus::zbus::{self, Connection};

#[derive(Clone, Debug)]
pub enum Bus {
    Session,
    System,
    /// A private bus of the tests.
    #[cfg_attr(not(all(test, feature = "it")), allow(dead_code))]
    Address(String),
}

impl Bus {
    pub fn builder(&self) -> zbus::connection::Builder<'static> {
        match self {
            Bus::Session => zbus::connection::Builder::session(),
            Bus::System => zbus::connection::Builder::system(),
            Bus::Address(a) => zbus::connection::Builder::address(a.as_str()),
        }
    }

    pub async fn connect(&self) -> zbus::Result<Connection> {
        self.builder().build().await
    }
}
