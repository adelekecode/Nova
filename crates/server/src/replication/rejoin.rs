//! `REPLICA OF`: a replica follows another primary of its stream, and a server that was replaced becomes a replica
//! again ([RFC 0021](../../../../docs/rfcs/0021-replication.md#an-old-primary-comes-back)).
//!
//! The command asks the other server first, with the same `JOIN` that a replica sends, and changes nothing unless the
//! other server has every change of this one. Only then does it store the new role and address, and the task that
//! follows connects again.

use std::sync::{Arc, PoisonError};

use nova_replication::{Position, Role, Terms};
use tracing::{info, warn};

use super::{Hub, replica, save};
use crate::commands::Refusal;

/// The directory, in the data directory, with the changes that only an old primary had, one file for each time.
pub const REPLACED_DIRECTORY: &str = "replaced";

impl Hub {
    /// Follows the primary at `address`, for `REPLICA OF`. Returns what the answer says.
    ///
    /// # Errors
    ///
    /// Says why it doesn't: the role of this server, the other server, or changes that only this server has.
    pub(super) async fn follow_other(self: &Arc<Self>, address: &str) -> Result<String, Refusal> {
        let role = self.role();
        refuse_role(role, false)?;
        if role == Role::Primary && self.failover_promotes() {
            return Err(Refusal::new(
                "FAILOVER_ON",
                "with failover on, the voters choose the primary, so a primary can't follow another server",
            ));
        }
        let options = (self.connect)(address)
            .map_err(|error| Refusal::new("INVALID_ARGUMENT", format!("{error:#}")))?;
        // A replica that follows there already is told so, rather than asked to connect again.
        if role == Role::Replica && self.lock_state().address == address {
            return Ok(format!("this replica follows {address} already"));
        }
        // A primary stops accepting writes first, so that it writes nothing that the other one lacks while it asks.
        let stopped = role == Role::Primary && self.stop_writes().await?;
        let refusal = match replica::probe(self, &options).await {
            Ok(replica::Probe::Fits) => None,
            Ok(replica::Probe::Refused(text)) => Some(Refusal::new(
                "PRIMARY_UNREACHABLE",
                format!("{address} refuses this server: {text}"),
            )),
            Ok(replica::Probe::Diverged(terms)) => Some(self.diverged(address, &terms)),
            Err(error) => Some(Refusal::new(
                "PRIMARY_UNREACHABLE",
                format!("{address} can't be followed: {error:#}"),
            )),
        };
        if let Some(refusal) = refusal {
            if stopped {
                self.resume_writes().await;
            }
            return Err(refusal);
        }
        let hub = Arc::clone(self);
        let to = address.to_owned();
        let became = tokio::task::spawn_blocking(move || hub.become_replica(&to, options)).await;
        match became
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result)
        {
            Ok(()) => Ok(format!("this server follows {address} now")),
            Err(error) => {
                warn!(error = format!("{error:#}"), "can't follow another primary");
                Err(Refusal::new("REPLICA_OF_FAILED", format!("{error:#}")))
            }
        }
    }

    /// Stores that this server is a replica of `address`, and has the task that follows connect there. Writes a file,
    /// so it runs on a thread for blocking work.
    ///
    /// # Errors
    ///
    /// Fails when the role changed meanwhile, or the state of replication can't be stored.
    fn become_replica(&self, address: &str, options: nova_client::Options) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        refuse_role(state.role, true).map_err(|refusal| anyhow::anyhow!(refusal.message))?;
        let was = state.role;
        let mut following = state.clone();
        following.role = Role::Replica;
        address.clone_into(&mut following.address);
        save(&self.path, &following)?;
        *state = following;
        drop(state);
        // A server that was replaced refuses writes already, and calculates no rollups.
        self.set_read_only(true);
        self.engine.set_following(true);
        *self.follow.lock().unwrap_or_else(PoisonError::into_inner) = Some(options);
        self.retarget.send_modify(|count| *count += 1);
        let position = Position::new(self.engine.durable_position()?.unwrap_or(0));
        info!(
            primary = address,
            was = was.name(),
            %position,
            "this server follows another primary"
        );
        Ok(())
    }

    /// Says how many changes only this server has, after the last that it shares with the other server's `terms`.
    fn diverged(&self, address: &str, terms: &Terms) -> Refusal {
        let shared = self.lock_state().terms.shared_with(terms);
        let last = self.engine.durable_position().ok().flatten().unwrap_or(0);
        let extra = last.saturating_sub(shared.get());
        Refusal::new(
            "DIVERGED",
            format!(
                "this server has {extra} changes after position {shared} that {address} doesn't have, so nothing \
                 changed. Keep this server's directory if they matter, and start a new replica of {address} with an \
                 empty one"
            ),
        )
    }

    /// Stops accepting writes, as for a handover. Returns whether this server was the primary.
    async fn stop_writes(self: &Arc<Self>) -> Result<bool, Refusal> {
        let hub = Arc::clone(self);
        let stopped = tokio::task::spawn_blocking(move || hub.begin_handover()).await;
        match stopped
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result)
        {
            Ok(last) => Ok(last.is_some()),
            Err(error) => Err(Refusal::new("REPLICA_OF_FAILED", format!("{error:#}"))),
        }
    }

    /// Accepts writes again, once the other server can't be followed.
    async fn resume_writes(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        let resumed = tokio::task::spawn_blocking(move || hub.end_handover()).await;
        if let Err(error) = resumed
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result)
        {
            warn!(error = format!("{error:#}"), "can't accept writes again");
        }
    }
}

/// Refuses `REPLICA OF` on a server that can't follow another one now. A primary stops writes first, and is then
/// handing over.
fn refuse_role(role: Role, stopped: bool) -> Result<(), Refusal> {
    let text = match role {
        Role::Replica | Role::Replaced | Role::Primary => return Ok(()),
        Role::HandingOver if stopped => return Ok(()),
        Role::Off => "replication is off for this server",
        Role::HandingOver => "this server hands over to a replica",
        Role::Installing => "this server is putting a copy of the data in place",
        Role::Witness => "this server is a witness, which has no data",
    };
    Err(Refusal::new("NOT_REPLICA", text))
}
