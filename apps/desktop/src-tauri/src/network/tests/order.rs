//! The copy made last wins, whatever arrives first. Several computers with
//! real sessions between them, and one pointer that goes from one to another.
use super::super::follow::{control_arrived, follow};
use super::*;
use crate::{clipboard::Content, flow::SwitchEvent};

fn text(text: &str) -> Content {
    Content::Text(text.into())
}
async fn copy(core: &Core, content: &str) {
    core.clipboard.write(text(content)).await.unwrap();
}
fn clip(core: &Core) -> String {
    match core.clipboard.peek() {
        Some(Content::Text(text)) => text,
        _ => String::new(),
    }
}
async fn within(limit: Duration, check: impl Fn() -> bool) -> bool {
    tokio::time::timeout(limit, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// Computers that trust each other and are linked by real sessions.
struct Lan {
    cores: Vec<Arc<Core>>,
    peers: Vec<Peer>,
    protocol: u32,
    directories: Vec<tempfile::TempDir>,
}
impl Lan {
    async fn new(count: usize) -> Self {
        Self::speaking(crate::link::PROTOCOL, count).await
    }
    async fn speaking(protocol: u32, count: usize) -> Self {
        let (mut cores, mut peers, mut directories) = (Vec::new(), Vec::new(), Vec::new());
        for n in 0..count {
            let (directory, core, peer) = receiving_fixture();
            core.data.lock().unwrap().peers.clear();
            peers.push(Peer {
                name: format!("Computer {n}"),
                ..peer
            });
            cores.push(core);
            directories.push(directory);
        }
        for (n, core) in cores.iter().enumerate() {
            for (m, peer) in peers.iter().enumerate() {
                if n != m {
                    core.data.lock().unwrap().peers.push(TrustedPeer {
                        peer: peer.clone(),
                        public_key: String::new(),
                    });
                }
            }
            allow_clipboard(core);
        }
        let lan = Self {
            cores,
            peers,
            protocol,
            directories,
        };
        for a in 0..count {
            for b in a + 1..count {
                lan.link(a, b).await;
            }
        }
        lan
    }
    async fn link(&self, a: usize, b: usize) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (local, remote) = noise_transport_pair();
        for (at, stream, noise, peer) in [
            (a, client.unwrap(), local, b),
            (b, server.unwrap().0, remote, a),
        ] {
            stream.set_nodelay(true).unwrap();
            install_session(
                self.cores[at].clone(),
                stream,
                noise,
                self.peers[peer].clone(),
                self.protocol,
                false,
            )
            .unwrap();
        }
    }
    /// The pointer of `a` goes to `b`, in the order a confirmed start has.
    fn go(&self, a: usize, b: usize) -> Uuid {
        let (from, to, id) = (&self.cores[a], &self.cores[b], &self.peers[b].id);
        let stay = from.clipboard_follow.set_off();
        let link = session(from, id).unwrap();
        let config =
            crate::flow::FlowConfig::new(FlowEdge::Right, FlowMode::Edge, 0, true, true).unwrap();
        let token = {
            let mut state = from.input.lock().unwrap();
            state.flow.peers.insert(id.clone(), config);
            let token = state
                .flow
                .begin_switch(id, config.edge, Instant::now(), link)
                .unwrap();
            assert!(state.flow.switch.apply(SwitchEvent::Started {
                peer: id.clone(),
                ok: true,
            }));
            token
        };
        control_arrived(to, &self.peers[a].id, Some(token), stay);
        follow_clipboard(from.clone(), id.clone(), Departure::Visit(token));
        token
    }
    /// Back over the edge: `b` sends its return and starts following.
    async fn back(&self, a: usize, b: usize, token: Uuid) {
        let (from, to) = (&self.cores[a], &self.cores[b]);
        let back = FlowPacket::Return { entry: 0.5 }.into_wire(Some(token));
        try_send(to, &self.peers[a].id, back);
        follow_clipboard(to.clone(), self.peers[a].id.clone(), Departure::Return);
        assert!(
            within(Duration::from_secs(3), || !crate::input::active_with(
                from,
                &self.peers[b].id
            ))
            .await
        );
    }
}

/// The copy before the last one takes longer than the late window to arrive.
#[tokio::test]
async fn a_late_copy_survives_a_slow_delivery_of_the_one_before() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "copied an hour ago").await;
    // 9.8 of the 10 seconds are gone; the delivery takes the rest and more.
    let left = Instant::now() - Duration::from_millis(9_800);
    core.clipboard_follow.pass_on().unwrap();
    tokio::spawn({
        let (core, id) = (core.clone(), peer.id.clone());
        async move { follow(&core, &id, Departure::Return, 1, left).await }
    });
    let Some(Wire::Clipboard { request, .. }) = remote.next().await else {
        panic!("expected the clipboard text");
    };
    // The slow app fills the clipboard inside the window.
    copy(&core, "the one Ctrl+C").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    remote
        .send(Wire::Ack {
            request,
            error: None,
        })
        .await;
    let next = tokio::time::timeout(Duration::from_secs(2), remote.next()).await;
    assert!(
        matches!(next, Ok(Some(Wire::Clipboard { text, .. })) if text == "the one Ctrl+C"),
        "the last copy never went out"
    );
}

/// X is large and still on its way to B when the user copies Y there, looks
/// at A for a moment and goes back to B.
#[tokio::test]
async fn a_large_older_copy_does_not_replace_a_newer_one_after_a_bounce() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(MAX_CLIPBOARD + 1);
    copy(b, "what b had").await;
    copy(a, &large).await;
    // Stands for the seconds that a large copy needs.
    let transfer = test_hold::hold(&receive_folder(b).unwrap());
    let visit = lan.go(0, 1);
    let id = &lan.peers[0].id;
    assert!(
        within(Duration::from_secs(3), || session(b, id)
            .unwrap()
            .clipboard
            .incoming
            .lock()
            .unwrap()
            .is_some())
        .await
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    copy(b, "y").await;
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    transfer.add_permits(100);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(clip(b), "y", "the older copy replaced the newer one on b");
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(clip(a), "y", "the newer copy never came along to a");
}

/// The same, but the user returns to A while X still travels: Y stays behind.
#[tokio::test]
async fn a_newer_copy_comes_along_after_a_bounce_during_a_large_one() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(MAX_CLIPBOARD + 1);
    copy(b, "what b had").await;
    copy(a, &large).await;
    let transfer = test_hold::hold(&receive_folder(b).unwrap());
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    copy(b, "y").await;
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    lan.back(0, 1, visit).await;
    transfer.add_permits(100);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(clip(b), "y");
    assert_eq!(clip(a), "y", "the newer copy never came along to a");
}

/// X appears late on A, after Y was copied on B, so B keeps Y. Y cannot
/// travel. Going back to B to paste Y must not find X there.
#[tokio::test]
async fn a_copy_that_gave_way_once_gives_way_again() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "before").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "before").await);
    // Something only b can use, such as a folder.
    b.clipboard
        .offer(vec![Content::Files(vec![folder(&lan, 1)])]);
    let kept = b.clipboard.sequence();
    copy(a, "x, from a slow app").await;
    let id = &lan.peers[1].id;
    assert!(
        within(Duration::from_secs(3), || a
            .clipboard_follow
            .copies()
            .get(id)
            .is_some_and(|copy| copy.state == "kept"))
        .await
    );
    assert_eq!(b.clipboard.sequence(), kept);
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        b.clipboard.sequence(),
        kept,
        "the copy that b had kept away replaced its newer one: {}",
        clip(b)
    );
}
fn folder(lan: &Lan, n: usize) -> PathBuf {
    lan.directories[n].path().to_path_buf()
}

/// C answers Ctrl+C slowly. Until then the user has copied something on B and
/// brought it home.
#[tokio::test]
async fn a_late_copy_from_a_third_computer_does_not_replace_a_newer_one() {
    let lan = Lan::new(3).await;
    let (a, b, c) = (&lan.cores[0], &lan.cores[1], &lan.cores[2]);
    copy(a, "old").await;
    let visit = lan.go(0, 2);
    assert!(within(Duration::from_secs(3), || clip(c) == "old").await);
    // Ctrl+C on c happens here.
    lan.back(0, 2, visit).await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    copy(b, "z, copied last").await;
    lan.back(0, 1, visit).await;
    assert!(within(Duration::from_secs(3), || clip(a) == "z, copied last").await);
    copy(c, "y, copied first").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip(a), "z, copied last");
}

/// The same with a copy made on A itself, once another visit has ended.
#[tokio::test]
async fn a_visit_elsewhere_does_not_make_a_late_copy_newer() {
    let lan = Lan::new(3).await;
    let (a, b, c) = (&lan.cores[0], &lan.cores[1], &lan.cores[2]);
    copy(a, "old").await;
    let visit = lan.go(0, 2);
    assert!(within(Duration::from_secs(3), || clip(c) == "old").await);
    // Ctrl+C on c happens here.
    lan.back(0, 2, visit).await;
    copy(a, "x, copied last").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "x, copied last").await);
    lan.back(0, 1, visit).await;
    copy(c, "y, copied first").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip(a), "x, copied last");
}

/// Reading a copy whose formats Windows renders on demand moves the counter.
#[tokio::test]
async fn a_copy_rendered_on_demand_is_known_to_the_peer_afterwards() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    a.clipboard.offer_on_demand(vec![text("x")]);
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "x").await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Something only b can use, such as a folder.
    b.clipboard
        .offer(vec![Content::Files(vec![folder(&lan, 1)])]);
    let kept = b.clipboard.sequence();
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(clip(a), "x");
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        b.clipboard.sequence(),
        kept,
        "a copy b had before replaced its newer one"
    );
}

#[tokio::test]
async fn a_visit_that_ends_during_a_transfer_is_not_shown_as_sending() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, &"long ".repeat(20_000)).await;
    let link = session(&core, &peer.id).unwrap();
    let config =
        crate::flow::FlowConfig::new(FlowEdge::Right, FlowMode::Edge, 0, true, true).unwrap();
    let token = {
        let mut state = core.input.lock().unwrap();
        state.flow.peers.insert(peer.id.clone(), config);
        let token = state
            .flow
            .begin_switch(&peer.id, config.edge, Instant::now(), link)
            .unwrap();
        state.flow.switch.apply(SwitchEvent::Started {
            peer: peer.id.clone(),
            ok: true,
        });
        token
    };
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Visit(token));
    assert!(matches!(remote.next().await, Some(Wire::FileStart { .. })));
    // The network goes away for good.
    drop(remote);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let copies = core.clipboard_follow.copies();
    assert_ne!(
        copies.get(&peer.id).map(|copy| copy.state),
        Some("sending"),
        "nothing is being sent any more"
    );
}

/// The return got lost with the connection. Control is here anyway, and what
/// the user copies here now is the newest copy.
#[tokio::test]
async fn a_copy_made_after_a_lost_connection_is_not_replaced() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "old").await;
    lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    copy(b, "y, from the visit").await;
    // The pointer crosses back, and the connection drops with the return in it.
    for (core, peer) in [(a, &lan.peers[1]), (b, &lan.peers[0])] {
        drop_session(core, &peer.id);
    }
    follow_clipboard(b.clone(), lan.peers[0].id.clone(), Departure::Return);
    tokio::time::sleep(Duration::from_millis(300)).await;
    copy(a, "z, copied at home later").await;
    lan.link(0, 1).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(clip(a), "z, copied at home later");
}

/// Long text is not small. Sending it again on every switch changes nothing:
/// the peer still has it, or it has something newer.
#[tokio::test]
async fn long_text_the_peer_has_is_not_streamed_on_every_switch() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(4 * 1024 * 1024);
    copy(a, &large).await;
    for _ in 0..3 {
        let visit = lan.go(0, 1);
        let id = &lan.peers[1].id;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(within(Duration::from_secs(20), || clip(b) == large).await);
        assert!(
            within(Duration::from_secs(20), || !session(a, id)
                .unwrap()
                .clipboard
                .outgoing
                .load(Ordering::SeqCst))
            .await
        );
        lan.back(0, 1, visit).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(a.transfers.lock().unwrap().len(), 1);
}

/// Large files copied on B still travel to A when the user copies a word on A
/// and goes back to B. The word is newer than what is on its way.
#[tokio::test]
async fn an_older_copy_on_its_way_here_does_not_hold_back_a_newer_one() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let visit = lan.go(0, 1);
    copy(b, &"y".repeat(MAX_CLIPBOARD + 1)).await;
    // Stands for the seconds that a large copy needs.
    let transfer = test_hold::hold(&receive_folder(a).unwrap());
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    copy(a, "x, copied last").await;
    lan.go(0, 1);
    let arrived = within(Duration::from_secs(3), || clip(b) == "x, copied last").await;
    transfer.add_permits(100);
    assert!(arrived, "x waits for a copy that is no longer wanted");
}

/// A user who copies and switches at random. Whatever the timing, the copy
/// made last is on the computer the pointer is on, and it follows home.
async fn wander(seed: u64, computers: usize, long: bool) -> Option<String> {
    let lan = Lan::new(computers).await;
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % below
    };
    let mut log = String::new();
    let mut at = 0;
    let mut visit = Uuid::nil();
    let mut expected = String::new();
    let start = Instant::now();
    for step in 0..14 {
        let pause = [0, 5, 20, 60, 150, 320][random(6) as usize];
        tokio::time::sleep(Duration::from_millis(pause)).await;
        let now = start.elapsed().as_millis();
        if random(5) < 2 {
            let size = if long && random(3) == 0 { 40_000 } else { 0 };
            expected = format!("{step}@{at}{}", " ".repeat(size));
            log += &format!("{now}: copy {step} on {at} ({size}); ");
            copy(&lan.cores[at], &expected).await;
        } else if at == 0 {
            at = 1 + random(computers as u64 - 1) as usize;
            log += &format!("{now}: to {at}; ");
            visit = lan.go(0, at);
        } else {
            log += &format!("{now}: home from {at}; ");
            lan.back(0, at, visit).await;
            at = 0;
        }
    }
    if expected.is_empty() {
        return None;
    }
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let mut seen = vec![(at, clip(&lan.cores[at]))];
    if at != 0 {
        lan.back(0, at, visit).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        seen.push((0, clip(&lan.cores[0])));
    }
    let wrong: Vec<_> = seen
        .iter()
        .filter(|(_, found)| *found != expected)
        .map(|(at, found)| format!("{at} has {:?}", found.trim_end()))
        .collect();
    (!wrong.is_empty()).then(|| {
        format!(
            "seed {seed}: {wrong:?}, expected {:?}. {log}",
            expected.trim_end()
        )
    })
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_copy_wins_however_the_pointer_wanders() {
    let mut walks = tokio::task::JoinSet::new();
    for seed in 0..16 {
        walks.spawn(wander(seed, 2, true));
        walks.spawn(wander(seed, 3, false));
    }
    while let Some(wrong) = walks.join_next().await {
        assert_eq!(wrong.unwrap(), None);
    }
}
