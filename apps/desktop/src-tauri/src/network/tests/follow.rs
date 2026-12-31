//! One Ctrl+C is enough, however fast the pointer moves on.
use super::super::follow::{follow, CopyStatus};
use super::*;
use crate::{clipboard::Content, flow::SwitchEvent, link::CLIPBOARD_FOLLOWS};

/// Longer than the follower waits between two looks at the clipboard.
const A_LOOK: Duration = Duration::from_millis(300);

fn text(text: &str) -> Content {
    Content::Text(text.into())
}
async fn copy(core: &Core, content: &str) {
    core.clipboard.write(text(content)).await.unwrap();
}
async fn clipboard_text(core: &Core) -> String {
    match core.clipboard.read(true, usize::MAX).await.unwrap() {
        Some(Content::Text(text)) => text,
        _ => panic!("expected text on the clipboard"),
    }
}
fn copy_status(core: &Core, id: &str) -> CopyStatus {
    core.clipboard_follow.copies().remove(id).expect("a status")
}

async fn delivered(core: &Core, id: &str) {
    settle(|| {
        let copies = core.clipboard_follow.copies();
        copies.get(id).is_some_and(|copy| copy.state == "delivered")
    })
    .await;
}

/// Puts this computer's pointer on `id`, as a confirmed Flow start does.
fn visit(core: &Arc<Core>, id: &str) -> Departure {
    let link = session(core, id).unwrap();
    let config =
        crate::flow::FlowConfig::new(FlowEdge::Right, FlowMode::Edge, 0, true, true).unwrap();
    let mut state = core.input.lock().unwrap();
    state.flow.peers.insert(id.into(), config);
    let token = state
        .flow
        .begin_switch(id, config.edge, Instant::now(), link)
        .unwrap();
    assert!(state.flow.switch.apply(SwitchEvent::Started {
        peer: id.into(),
        ok: true,
    }));
    Departure::Visit(token)
}
/// The peer's pointer pushed this computer's back home.
async fn come_home(remote: &mut TestPeer, departure: Departure) {
    let Departure::Visit(token) = departure else {
        panic!("only a visit comes home");
    };
    remote
        .send(Wire::Flow {
            session: token,
            packet: FlowPacket::Return { entry: 0.5 },
        })
        .await;
    assert!(matches!(
        remote.next().await,
        Some(Wire::Flow {
            packet: FlowPacket::Stop,
            ..
        })
    ));
}
/// The next text the session shares, which the peer then takes or refuses.
async fn answer_text(remote: &mut TestPeer, error: Option<&str>) -> (String, Option<Share>) {
    let Some(Wire::Clipboard {
        request,
        text,
        share,
    }) = remote.next().await
    else {
        panic!("expected the clipboard text");
    };
    remote
        .send(Wire::Ack {
            request,
            error: error.map(str::to_owned),
        })
        .await;
    (text, share)
}
/// Shares text with the session and returns its refusal, if any.
async fn share_text(remote: &mut TestPeer, text: &str, share: Option<Share>) -> Option<String> {
    remote
        .send(Wire::Clipboard {
            request: text.into(),
            text: text.into(),
            share,
        })
        .await;
    match remote.next().await {
        Some(Wire::Ack { error, .. }) => error,
        _ => panic!("expected an answer"),
    }
}
async fn quiet(remote: &mut TestPeer) {
    tokio::time::sleep(A_LOOK).await;
    remote.sync().await;
}
async fn settle(check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the expected state never came");
}

#[tokio::test]
async fn a_copy_that_appears_after_the_switch_still_arrives() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    // Older peers cannot tell a late copy from any other, and need not.
    for protocol in [crate::link::PROTOCOL, crate::link::SCOPED_FLOW] {
        let mut remote = connected_session(&core, &peer, protocol).await;
        copy(&core, "before").await;
        let departure = visit(&core, &peer.id);
        follow_clipboard(core.clone(), peer.id.clone(), departure);
        assert_eq!(remote.take_text().await, "before");
        // The app answers Ctrl+C only now, with the pointer already away.
        tokio::time::sleep(A_LOOK).await;
        copy(&core, "after").await;
        let (sent, share) = answer_text(&mut remote, None).await;
        assert_eq!(sent, "after");
        assert_eq!(share, (protocol >= CLIPBOARD_FOLLOWS).then_some(Share::New));
        // Each copy goes out once.
        quiet(&mut remote).await;
        come_home(&mut remote, departure).await;
        // What is copied here now stays here until the next switch.
        copy(&core, "at home").await;
        quiet(&mut remote).await;
        disconnect(&core, &peer.id).unwrap();
    }
}

#[tokio::test]
async fn a_copy_that_appears_after_returning_still_arrives() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "old").await;
    core.clipboard_follow.arrived(core.clipboard.sequence());
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    // Nothing was copied during the visit, and the peer is told so.
    assert_eq!(
        answer_text(&mut remote, None).await,
        ("old".into(), Some(Share::Known))
    );
    tokio::time::sleep(A_LOOK).await;
    copy(&core, "copied on the way out").await;
    assert_eq!(
        answer_text(&mut remote, None).await,
        ("copied on the way out".into(), Some(Share::New))
    );
    // The pointer is back on this computer.
    core.clipboard_follow.arrived(core.clipboard.sequence());
    copy(&core, "next visit").await;
    quiet(&mut remote).await;
}

#[tokio::test]
async fn only_a_copy_made_around_the_switch_follows() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "copied here").await;
    let long_ago = Instant::now() - Duration::from_secs(11);
    core.clipboard_follow.pass_on().unwrap();
    let task = tokio::spawn({
        let (core, id) = (core.clone(), peer.id.clone());
        async move { follow(&core, &id, Departure::Return, 1, long_ago).await }
    });
    // The switch itself is never too late to bring the copy along.
    assert_eq!(remote.take_text().await, "copied here");
    task.await.unwrap();
    copy(&core, "someone else, later").await;
    quiet(&mut remote).await;
}

#[tokio::test]
async fn passing_trouble_only_delays_a_copy() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "patience").await;
    // Another app has this computer's clipboard open for a while.
    core.clipboard.occupy(3);
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    for refusal in [
        SHARING_OWN_CLIPBOARD,
        FINISHING_CLIPBOARD,
        TOO_MANY_TRANSFERS,
        crate::clipboard::OCCUPIED,
    ] {
        let (sent, _) = answer_text(&mut remote, Some(refusal)).await;
        assert_eq!(sent, "patience");
        assert!(core.warnings.lock().unwrap().is_empty());
    }
    assert_eq!(copy_status(&core, &peer.id).state, "waiting");
    assert_eq!(remote.take_text().await, "patience");
    delivered(&core, &peer.id).await;
    let status = copy_status(&core, &peer.id);
    assert_eq!(
        (status.direction, status.content, status.reason),
        ("sent", Some("text"), None)
    );
}

#[tokio::test]
async fn a_lasting_refusal_is_explained_once_and_the_next_copy_clears_it() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "refused").await;
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    let reason =
        "Clipboard sharing requires the global switch and this peer's clipboard permission.";
    answer_text(&mut remote, Some(reason)).await;
    quiet(&mut remote).await;
    let status = copy_status(&core, &peer.id);
    assert_eq!(
        (status.state, status.reason.as_deref()),
        ("failed", Some(reason))
    );
    assert_eq!(
        *core.warnings.lock().unwrap(),
        [format!("The last copy did not reach Test peer: {reason}")]
    );
    copy(&core, "allowed").await;
    assert_eq!(remote.take_text().await, "allowed");
    delivered(&core, &peer.id).await;
    assert!(core.warnings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_app_that_empties_the_clipboard_first_gets_time_to_fill_it() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    core.clipboard.offer(vec![]);
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    settle(|| core.clipboard.reads() > 0).await;
    // macOS counts clearing the pasteboard, not filling it.
    core.clipboard.fill(vec![text("filled")]);
    assert_eq!(remote.take_text().await, "filled");
}

#[tokio::test]
async fn a_copy_on_its_way_through_reaches_the_third_computer() {
    let (_directory, core, second) = receiving_fixture();
    let third = Peer {
        id: Uuid::new_v4().to_string(),
        name: "Third".into(),
        ..second.clone()
    };
    core.data.lock().unwrap().peers.push(TrustedPeer {
        peer: third.clone(),
        public_key: String::new(),
    });
    allow_clipboard(&core);
    let mut b = connected_session(&core, &second, crate::link::PROTOCOL).await;
    let mut c = connected_session(&core, &third, crate::link::PROTOCOL).await;
    copy(&core, "older").await;
    core.clipboard_follow.arrived(core.clipboard.sequence());
    // Back from B and straight on to C, before B's copy is here.
    let departure = visit(&core, &third.id);
    follow_clipboard(core.clone(), third.id.clone(), departure);
    assert_eq!(c.take_text().await, "older");
    assert_eq!(share_text(&mut b, "from b", Some(Share::New)).await, None);
    assert_eq!(
        answer_text(&mut c, None).await,
        ("from b".into(), Some(Share::New))
    );
    // B's own copy does not come back to it, and C gets it once.
    quiet(&mut b).await;
    quiet(&mut c).await;
    // Even a copy that takes far longer than the late window goes on.
    core.clipboard_follow.pass_on().unwrap();
    quiet(&mut c).await;
    assert_eq!(share_text(&mut b, "slow", Some(Share::New)).await, None);
    assert_eq!(c.take_text().await, "slow");
}

#[tokio::test]
async fn an_older_copy_never_replaces_a_newer_one() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "before the visit").await;
    core.clipboard_follow.arrived(core.clipboard.sequence());
    // The peer's fresh copy wins over what was here before control arrived.
    assert_eq!(share_text(&mut remote, "x", Some(Share::New)).await, None);
    assert_eq!(clipboard_text(&core).await, "x");
    // The user copies here. A late copy from the peer is older than that.
    copy(&core, "y").await;
    for share in [Share::New, Share::Known] {
        assert_eq!(
            share_text(&mut remote, "late", Some(share))
                .await
                .as_deref(),
            Some(NEWER_COPY)
        );
    }
    // Something that clears the clipboard, as password managers do, leaves
    // nothing worth keeping.
    core.clipboard.offer(vec![]);
    assert_eq!(
        share_text(&mut remote, "late", Some(Share::New)).await,
        None
    );
    copy(&core, "y").await;
    // The next visit: the peer still has x, and y never reached it.
    core.clipboard_follow.arrived(core.clipboard.sequence());
    assert_eq!(
        share_text(&mut remote, "x", Some(Share::Known))
            .await
            .as_deref(),
        Some(NEWER_COPY)
    );
    assert_eq!(clipboard_text(&core).await, "y");
    // What the user sends or copies on purpose always arrives.
    assert_eq!(share_text(&mut remote, "x", Some(Share::New)).await, None);
    copy(&core, "z").await;
    assert_eq!(share_text(&mut remote, "sent by hand", None).await, None);
    assert_eq!(clipboard_text(&core).await, "sent by hand");
}

#[tokio::test]
async fn copying_again_while_a_picture_arrives_keeps_the_new_copy() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let contents = [
        (
            ClipboardFormat::Image {
                width: 1,
                height: 1,
            },
            b"rgba",
        ),
        (ClipboardFormat::Files(vec![("a.txt".into(), 4)]), b"file"),
        (ClipboardFormat::Text, b"text"),
    ];
    // Even when nobody saw control arrive here, as after a lost connection.
    let seen = [true, false];
    for ((format, payload), seen) in contents
        .into_iter()
        .flat_map(|content| seen.map(|seen| (content.clone(), seen)))
    {
        let sequence = core.clipboard.sequence();
        core.clipboard_follow.arrived(sequence.filter(|_| seen));
        let request = Uuid::new_v4().to_string();
        remote
            .send(Wire::FileStart {
                clipboard: Some(format),
                share: Some(Share::New),
                request: request.clone(),
                name: "Clipboard".into(),
                bytes: 4,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        copy(&core, "newer").await;
        remote
            .send(Wire::FileChunk {
                request: request.clone(),
                data: STANDARD.encode(payload),
            })
            .await;
        remote.send(Wire::FileEnd { request }).await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: Some(error), .. }) if error == NEWER_COPY
        ));
        assert_eq!(clipboard_text(&core).await, "newer");
    }
    assert!(clipboard_folders(&core).is_empty());
}

#[tokio::test]
async fn copying_the_same_text_again_shares_it_again() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    assert_eq!(
        share_text(&mut remote, "word", Some(Share::New)).await,
        None
    );
    // Not an echo: the user copied the word here, and the peer has moved on.
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    quiet(&mut remote).await;
    copy(&core, "word").await;
    assert_eq!(
        answer_text(&mut remote, None).await,
        ("word".into(), Some(Share::New))
    );
}

#[tokio::test]
async fn text_that_is_already_here_keeps_its_formatting() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "rich").await;
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    assert_eq!(remote.take_text().await, "rich");
    settle(|| core.clipboard_sync.sequence(&peer.id).is_some()).await;
    let before = core.clipboard.sequence();
    assert_eq!(share_text(&mut remote, "rich", None).await, None);
    assert_eq!(core.clipboard.sequence(), before);
}

#[tokio::test]
async fn long_text_travels_as_a_stream() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    core.data.lock().unwrap().peers[0].peer.permissions.files = false;
    let long = "linha longa é útil\n".repeat(20_000);
    // Six bytes each in a message, so even short text can be too long for one.
    let control = "\u{1}".repeat(MAX_CLIPBOARD);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    for content in [&long, &control] {
        copy(&core, content).await;
        follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
        let (format, payload) = remote.accept().await;
        assert!(matches!(format, Some(ClipboardFormat::Text)));
        assert!(payload == content.as_bytes());
        delivered(&core, &peer.id).await;
        assert_eq!(copy_status(&core, &peer.id).content, Some("text"));
    }
    core.clipboard_follow.arrived(core.clipboard.sequence());
    let mut chunks = long.as_bytes().chunks(CHUNK);
    assert_eq!(
        remote
            .push(
                Some(ClipboardFormat::Text),
                "Clipboard",
                chunks.next().unwrap()
            )
            .await
            .as_deref(),
        // The first chunk happens to end inside a letter.
        std::str::from_utf8(&long.as_bytes()[..CHUNK])
            .err()
            .map(|_| "The received text is invalid.")
    );
    assert_eq!(
        remote
            .push(Some(ClipboardFormat::Text), "Clipboard", b"curto")
            .await,
        None
    );
    assert_eq!(clipboard_text(&core).await, "curto");
    assert!(ClipboardFormat::Text
        .validate(MAX_LONG_TEXT as u64 + 1)
        .is_err());

    // Older peers cannot read the stream, so the person learns why.
    disconnect(&core, &peer.id).unwrap();
    let mut older = connected_session(&core, &peer, crate::link::CAPS_LOCK_SYNC).await;
    copy(&core, &long).await;
    assert_eq!(
        send_clipboard(core.clone(), &peer.id).await,
        Err("Clipboard text exceeds 24 KiB.".into())
    );
    older.sync().await;
}

#[test]
fn older_peers_read_and_write_the_same_messages() {
    // Neither side of the new field may disturb a peer that does not know it.
    let old = r#"{"kind":"clipboard","request":"r","text":"t"}"#;
    let parsed: Wire = serde_json::from_str(old).unwrap();
    assert!(matches!(parsed, Wire::Clipboard { share: None, .. }));
    assert_eq!(serde_json::to_string(&parsed).unwrap(), old);
    let old = r#"{"kind":"file_start","request":"r","name":"n","bytes":1}"#;
    let parsed: Wire = serde_json::from_str(old).unwrap();
    assert_eq!(serde_json::to_string(&parsed).unwrap(), old);
}

#[tokio::test]
async fn return_control_brings_along_what_was_copied_during_the_visit() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "from before the visit").await;
    core.clipboard_follow.arrived(core.clipboard.sequence());
    let released = Some(Ended::Receiving {
        owes_clipboard: true,
    });
    control_released(&core, &peer.id, released);
    quiet(&mut remote).await;
    // Even when the app is slow to put it there.
    copy(&core, "from the visit").await;
    assert_eq!(
        answer_text(&mut remote, None).await,
        ("from the visit".into(), Some(Share::New))
    );
    core.clipboard_follow.arrived(core.clipboard.sequence());
    copy(&core, "another").await;
    control_released(&core, &peer.id, released);
    assert_eq!(remote.take_text().await, "another");
    // The edge already took care of this one.
    let over_the_edge = Some(Ended::Receiving {
        owes_clipboard: false,
    });
    core.clipboard_follow.arrived(core.clipboard.sequence());
    copy(&core, "private").await;
    control_released(&core, &peer.id, over_the_edge);
    quiet(&mut remote).await;
}

#[tokio::test]
async fn return_control_accepts_the_copy_made_during_the_visit() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    core.clipboard_follow.arrived(core.clipboard.sequence());
    copy(&core, "copied before leaving").await;
    let departure = visit(&core, &peer.id);
    follow_clipboard(core.clone(), peer.id.clone(), departure);
    assert_eq!(remote.take_text().await, "copied before leaving");
    delivered(&core, &peer.id).await;
    let Departure::Visit(token) = departure else {
        unreachable!()
    };
    // Someone chose Return control on the peer.
    let stop = Wire::Flow {
        session: token,
        packet: FlowPacket::Stop,
    };
    remote.send(stop).await;
    assert_eq!(
        share_text(&mut remote, "copied there", Some(Share::New)).await,
        None
    );
    copy(&core, "copied back here").await;
    assert_eq!(
        share_text(&mut remote, "too late", Some(Share::New))
            .await
            .as_deref(),
        Some(NEWER_COPY)
    );
}

#[tokio::test]
async fn a_connection_lost_during_the_return_only_delays_the_copy() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, &"long ".repeat(20_000)).await;
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    assert!(matches!(remote.next().await, Some(Wire::FileStart { .. })));
    disconnect(&core, &peer.id).unwrap();
    drop(remote);
    tokio::time::sleep(A_LOOK).await;
    assert!(core.warnings.lock().unwrap().is_empty());
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let (_, payload) = remote.accept().await;
    assert_eq!(payload.len(), 100_000);
    delivered(&core, &peer.id).await;
}

#[tokio::test]
async fn copies_that_gave_way_are_not_listed_as_failed_transfers() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, &"long ".repeat(20_000)).await;
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    for refusal in [SHARING_OWN_CLIPBOARD, TOO_MANY_TRANSFERS, NEWER_COPY] {
        let Some(Wire::FileStart { request, .. }) = remote.next().await else {
            panic!("expected the copy to be offered again");
        };
        let error = Some(refusal.into());
        remote.send(Wire::Ack { request, error }).await;
        assert!(matches!(remote.next().await, Some(Wire::FileAbort { .. })));
    }
    settle(|| {
        let copies = core.clipboard_follow.copies();
        copies.values().any(|copy| copy.state == "kept")
    })
    .await;
    assert!(core.transfers.lock().unwrap().is_empty());
    assert!(core.warnings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_copy_this_computer_turned_down_is_explained_here_too() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    core.data.lock().unwrap().peers[0].peer.permissions.files = false;
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let offer = |share| Wire::FileStart {
        clipboard: Some(ClipboardFormat::Files(vec![("a.txt".into(), 4)])),
        share,
        request: Uuid::new_v4().to_string(),
        name: "Clipboard".into(),
        bytes: 4,
    };
    // Whoever sends it by hand sees the refusal there.
    remote.send(offer(None)).await;
    assert!(matches!(
        remote.next().await,
        Some(Wire::Ack { error: Some(_), .. })
    ));
    assert!(core.clipboard_follow.copies().is_empty());
    remote.send(offer(Some(Share::New))).await;
    let Some(Wire::Ack { error, .. }) = remote.next().await else {
        panic!("expected an answer");
    };
    let status = copy_status(&core, &peer.id);
    assert_eq!(
        (status.direction, status.state, status.content),
        ("received", "failed", Some("files"))
    );
    assert!(error.is_some() && status.reason == error);
    let shown = serde_json::to_value(crate::flow::status(&core)).unwrap();
    assert_eq!(shown["copies"][&peer.id]["state"], "failed");
    // The next one that arrives takes its place.
    assert_eq!(
        share_text(&mut remote, "fine", Some(Share::New)).await,
        None
    );
    assert_eq!(copy_status(&core, &peer.id).state, "delivered");
}
