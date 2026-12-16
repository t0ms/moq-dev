use super::*;

#[test]
fn reserved_paths_never_become_peer_identities() {
	let (cluster, _driver) = Cluster::new(Options::default()).unwrap();
	let cluster = cluster.with_connect(Default::default(), Default::default());
	for path in ["/.cluster", "//.cluster//private", "/a/../.cluster/private"] {
		let url = format!("https://peer.example{path}?jwt=private");
		let peer = Peer::new(&url);
		assert!(!format!("{peer:?}").contains("private"));
		let err = cluster.connect(peer.clone()).unwrap_err();
		assert!(!format!("{err:#}").contains("private"));
		let config = Config {
			connect: vec![peer],
			node: Some(url.clone()),
			..Default::default()
		};
		assert!(config.lan_node().is_err());
		assert!(Cluster::new(Options::new(config)).is_err());
		assert!(lan_addresses(&url, &mut [url.parse().unwrap()], "new").is_err());
	}
	for path in ["/ordinary", "/.clusterish"] {
		assert!(
			cluster
				.connect(Peer::new(format!("https://peer.example{path}")))
				.is_ok()
		);
	}
}
