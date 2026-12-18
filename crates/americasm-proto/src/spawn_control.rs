//! Server control of a player's spawn, shared by the server, the client and script runtimes.
//!
//! A server script holds a player at the spawn (`SetPlayerSpawnHold`) or makes them take no
//! damage (`SetPlayerInvincible`) through two player state bags only the server may write. The
//! client sends [`PLAYER_READY_EVENT`] once per connection when the player is fully in.

/// Player state bag: `true` while the player is held at the spawn (frozen, no damage taken or
/// dealt, the server's loading page stays up).
pub const SPAWN_HOLD_BAG_KEY: &str = "player:spawnHold";
/// Player state bag: `true` while the player takes no damage.
pub const INVINCIBLE_BAG_KEY: &str = "player:invincible";
/// Client and server event: the player is in the world, on the server's spawn, as their saved
/// character, with no character swap left.
pub const PLAYER_READY_EVENT: &str = "americasm:playerReady";

use crate::state_bag::{BagTarget, BagValue, StateBagStore};
use crate::types::PlayerId;

/// What the server asked for one player: held at the spawn, and/or no damage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpawnGuard {
    /// [`SPAWN_HOLD_BAG_KEY`] is `true`.
    pub held: bool,
    /// [`INVINCIBLE_BAG_KEY`] is `true`.
    pub invincible: bool,
}

impl SpawnGuard {
    /// Reads `player`'s two bags (anything but `true` is off).
    pub fn from_bags(bags: &StateBagStore, player: PlayerId) -> Self {
        let on = |key| {
            matches!(
                bags.get(BagTarget::Player(player), key),
                Some(BagValue::Bool(true))
            )
        };
        Self {
            held: on(SPAWN_HOLD_BAG_KEY),
            invincible: on(INVINCIBLE_BAG_KEY),
        }
    }

    /// A held player takes no damage either.
    pub fn takes_no_damage(self) -> bool {
        self.held || self.invincible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_that_players_true_bags() {
        let me = PlayerId(3);
        let mut bags = StateBagStore::new();
        assert_eq!(SpawnGuard::from_bags(&bags, me), SpawnGuard::default());
        bags.apply_authoritative(
            BagTarget::Player(me),
            SPAWN_HOLD_BAG_KEY,
            BagValue::Bool(true),
            true,
        );
        bags.apply_authoritative(
            BagTarget::Player(PlayerId(4)),
            INVINCIBLE_BAG_KEY,
            BagValue::Bool(true),
            true,
        );
        let g = SpawnGuard::from_bags(&bags, me);
        assert!(g.held && !g.invincible && g.takes_no_damage());
        bags.apply_authoritative(
            BagTarget::Player(me),
            SPAWN_HOLD_BAG_KEY,
            BagValue::Bool(false),
            true,
        );
        bags.apply_authoritative(
            BagTarget::Player(me),
            INVINCIBLE_BAG_KEY,
            BagValue::Int(1),
            true,
        );
        assert_eq!(SpawnGuard::from_bags(&bags, me), SpawnGuard::default());
        bags.apply_authoritative(
            BagTarget::Player(me),
            INVINCIBLE_BAG_KEY,
            BagValue::Bool(true),
            true,
        );
        let g = SpawnGuard::from_bags(&bags, me);
        assert!(!g.held && g.takes_no_damage());
    }
}
