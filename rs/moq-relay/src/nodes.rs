//! The local cluster view shared by embedders and the internal `/nodes` endpoint.
//!
//! Lists every peer this relay is configured to dial, whether or not a session
//! is up, with its live sessions and when one last connected. A peer's history
//! is keyed by its dial identity, so it survives failed attempts and a dial
//! restarted for a new cost or credential, and is retired only when the peer
//! leaves the dial set. Accepted peer sessions are not listed: a peer declares
//! no URL, so there is nothing to name it by.

use std::{collections::BTreeMap, sync::Arc, task::Poll};

use serde::Serialize;

use crate::cluster::PeerKey;

#[cfg(test)]
mod test;

/// Outbound cluster peers by dial identity.
#[derive(Clone, Default)]
pub(crate) struct Nodes {
	state: kio::Producer<State>,
}

#[derive(Default)]
struct State {
	peers: BTreeMap<PeerKey, Peer>,
	revision: u64,
}

#[derive(Default)]
struct Peer {
	/// The owning dial and transport of each live session, by `conn` id.
	connections: BTreeMap<u64, (Arc<PeerKey>, moq_tokio::Transport)>,
	last_connected: Option<kio::clock::Instant>,
}

/// A read-only view of configured outbound peers. Clones advance independently.
#[derive(Clone)]
pub struct Peers {
	state: kio::Consumer<State>,
	seen: Option<u64>,
}

impl Peers {
	/// Read the current dial set and mark it seen. Empty after cluster close.
	pub fn snapshot(&mut self) -> PeerSnapshot {
		let state = self.state.read();
		self.seen = Some(state.revision);
		state.snapshot()
	}

	/// Return the latest snapshot on first use and after each change since the
	/// last read. Changes can coalesce. Returns `None` once the cluster closes.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<PeerSnapshot>> {
		self.state
			.poll(waiter, |state| {
				if state.is_closed() || self.seen == Some(state.revision) {
					return Poll::Pending;
				}
				Poll::Ready((state.revision, state.snapshot()))
			})
			.map(|result| {
				let (revision, snapshot) = result.ok()?;
				self.seen = Some(revision);
				Some(snapshot)
			})
	}
}

/// The outbound dial set at one instant, also served at `/nodes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PeerSnapshot {
	/// Configured peers in canonical URL order, connected or not.
	#[serde(rename = "nodes")]
	pub peers: Vec<PeerState>,
}

/// One configured outbound peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PeerState {
	/// Canonical dial identity without userinfo, query or fragment. LAN peers
	/// without a node URL use their per-run mDNS instance in URL form.
	#[serde(rename = "node")]
	pub url: String,
	/// Live sessions in id order. Empty while connecting or retrying.
	pub connections: Vec<PeerConnection>,
	/// Latest successful handshake, retained across disconnects until removal.
	#[serde(rename = "last_connected_seconds_ago", serialize_with = "seconds_ago")]
	pub last_connected: Option<kio::clock::Instant>,
}

fn seconds_ago<S: serde::Serializer>(at: &Option<kio::clock::Instant>, serializer: S) -> Result<S::Ok, S::Error> {
	at.map(|at| at.elapsed().as_secs_f64()).serialize(serializer)
}

/// A live outbound cluster session.
#[serde_with::serde_as]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PeerConnection {
	/// Process-local `conn` id matching the session's log span.
	pub id: u64,
	/// The transport the session runs over.
	#[serde_as(as = "serde_with::DisplayFromStr")]
	pub transport: moq_tokio::Transport,
}

impl State {
	fn snapshot(&self) -> PeerSnapshot {
		let peers = self
			.peers
			.iter()
			.map(|(peer, entry)| PeerState {
				url: peer.to_string(),
				connections: entry
					.connections
					.iter()
					.map(|(&id, &(_, transport))| PeerConnection { id, transport })
					.collect(),
				last_connected: entry.last_connected,
			})
			.collect();
		PeerSnapshot { peers }
	}
}

/// One dial's sessions. A replacement shares its key but has its own allocation.
pub(crate) struct Dial {
	nodes: Nodes,
	peer: Arc<PeerKey>,
}

impl Nodes {
	pub(crate) fn observer(&self) -> Peers {
		Peers {
			state: self.state.consume(),
			seen: None,
		}
	}

	pub(crate) fn dial(&self, peer: &PeerKey) -> Dial {
		if let Ok(mut state) = self.state.write()
			&& !state.peers.contains_key(peer)
		{
			state.peers.insert(peer.clone(), Peer::default());
			state.revision += 1;
		}
		Dial {
			nodes: self.clone(),
			peer: Arc::new(peer.clone()),
		}
	}

	/// Retire a peer's history only when it leaves the dial set.
	pub(crate) fn retain(&self, keep: impl Fn(&PeerKey) -> bool) {
		if let Ok(mut state) = self.state.write()
			&& state.peers.keys().any(|peer| !keep(peer))
		{
			state.peers.retain(|peer, _| keep(peer));
			state.revision += 1;
		}
	}

	pub(crate) fn close(&self) {
		if let Ok(mut state) = self.state.write() {
			state.peers.clear();
			state.close();
		}
	}
}

impl Dial {
	/// Apply one lifecycle observation of session `id`, which this dial owns.
	pub(crate) fn observe(&self, id: u64, observation: &moq_tokio::connection::Observation) {
		let Ok(mut state) = self.nodes.state.write() else {
			return;
		};
		let Some(peer) = state.peers.get(self.peer.as_ref()) else {
			return;
		};
		use moq_tokio::connection::Phase;
		let transport = match observation.phase {
			Phase::Connected { transport, .. } | Phase::Migrating { transport, .. } => Some(transport),
			_ => None,
		};
		let last_connected = peer.last_connected.max(observation.last_connected);
		if peer.last_connected == last_connected && peer.connections.get(&id).map(|(_, t)| *t) == transport {
			return;
		}
		let peer = state.peers.get_mut(self.peer.as_ref()).unwrap();
		peer.last_connected = last_connected;
		if let Some(transport) = transport {
			peer.connections.insert(id, (self.peer.clone(), transport));
		} else {
			peer.connections.remove(&id);
		}
		state.revision += 1;
	}

	/// Clear only this dial's sessions, keeping the peer's history.
	pub(crate) fn disconnected(&self) {
		let Ok(mut state) = self.nodes.state.write() else {
			return;
		};
		let Some(peer) = state.peers.get(self.peer.as_ref()) else {
			return;
		};
		if peer.connections.values().any(|(dial, _)| Arc::ptr_eq(dial, &self.peer)) {
			let peer = state.peers.get_mut(self.peer.as_ref()).unwrap();
			peer.connections.retain(|_, (dial, _)| !Arc::ptr_eq(dial, &self.peer));
			state.revision += 1;
		}
	}
}

impl Drop for Dial {
	fn drop(&mut self) {
		self.disconnected();
	}
}
