//! One Ctrl+C is enough, however fast the pointer moves on.
use super::super::follow::{control_arrived, follow, CopyStatus};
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

async fn reaches(core: &Core, id: &str, state: &str) {
    settle(|| {
        let copies = core.clipboard_follow.copies();
        copies.get(id).is_some_and(|copy| copy.state == state)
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
/// The pointer of this computer has been on a peer and is home again.
fn been_there(core: &Core) -> Stay {
    let stay = set_off(core, "", Uuid::new_v4()).unwrap();
    control_came_home(core);
    stay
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
        assert_eq!(share.is_some(), protocol >= CLIPBOARD_FOLLOWS);
        assert!(share.is_none_or(|share| !share.found));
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
    let stay = Stay::of_another(7);
    control_arrived(&core, &peer.id, None, Some(stay));
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    // Nothing was copied during the visit, and the peer is told so.
    let (sent, share) = answer_text(&mut remote, None).await;
    assert!(sent == "old" && share.unwrap().found);
    tokio::time::sleep(A_LOOK).await;
    copy(&core, "copied on the way out").await;
    let (sent, share) = answer_text(&mut remote, None).await;
    assert_eq!(sent, "copied on the way out");
    assert!(stay.is_when(share.unwrap()) && !share.unwrap().found);
    // The pointer is back on this computer.
    control_came_home(&core);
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
    reaches(&core, &peer.id, "delivered").await;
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
    reaches(&core, &peer.id, "delivered").await;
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
    // Back from B and straight on to C, before B's copy is here.
    let on_b = been_there(&core);
    let departure = visit(&core, &third.id);
    follow_clipboard(core.clone(), third.id.clone(), departure);
    assert_eq!(c.take_text().await, "older");
    assert_eq!(share_text(&mut b, "from b", on_b.copy(1)).await, None);
    assert_eq!(
        answer_text(&mut c, None).await,
        ("from b".into(), on_b.copy(1))
    );
    // B's own copy does not come back to it, and C gets it once.
    quiet(&mut b).await;
    quiet(&mut c).await;
    // Even a copy that takes far longer than the late window goes on.
    core.clipboard_follow.pass_on().unwrap();
    quiet(&mut c).await;
    assert_eq!(share_text(&mut b, "slow", on_b.copy(2)).await, None);
    assert_eq!(c.take_text().await, "slow");
}

#[tokio::test]
async fn an_older_copy_never_replaces_a_newer_one() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "before the visit").await;
    let first = been_there(&core);
    // The peer's fresh copy wins over what was here before the visit.
    assert_eq!(share_text(&mut remote, "x", first.copy(1)).await, None);
    assert_eq!(clipboard_text(&core).await, "x");
    // The user copies here. A late copy from the peer is older than that, and
    // stays so on any later visit.
    copy(&core, "y").await;
    let second = been_there(&core);
    for _ in 0..2 {
        assert_eq!(
            share_text(&mut remote, "late", first.copy(2))
                .await
                .as_deref(),
            Some(NEWER_COPY)
        );
    }
    assert_eq!(clipboard_text(&core).await, "y");
    // Something that clears the clipboard, as password managers do, leaves
    // nothing worth keeping.
    core.clipboard.offer(vec![]);
    assert_eq!(share_text(&mut remote, "late", first.copy(2)).await, None);
    assert_eq!(share_text(&mut remote, "z", second.copy(3)).await, None);
    // What the user sends on purpose always arrives.
    copy(&core, "mine").await;
    assert_eq!(share_text(&mut remote, "sent by hand", None).await, None);
    assert_eq!(clipboard_text(&core).await, "sent by hand");
}

/// Two pointers do not know of each other's copies. Whoever arrives brings
/// what they copied, once.
#[tokio::test]
async fn a_pointer_brings_its_copy_to_a_computer_that_is_used_too() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "copied here").await;
    let pointer = Uuid::new_v4();
    let theirs = |stay| Stay::by(pointer, stay);
    control_arrived(&core, &peer.id, None, Some(theirs(2)));
    let brought = theirs(1).copy(1);
    assert_eq!(share_text(&mut remote, "brought", brought).await, None);
    // Much later, someone copies here with this computer's own mouse.
    control_arrived(&core, &peer.id, None, None);
    copy(&core, "copied here later").await;
    control_arrived(&core, &peer.id, None, Some(theirs(4)));
    let again = share_text(&mut remote, "brought", brought).await;
    assert_eq!(again.as_deref(), Some(NEWER_COPY));
    let next = theirs(3).copy(2);
    assert_eq!(share_text(&mut remote, "copied next", next).await, None);
    // Something that was only found there comes along when this computer has
    // nothing that the other one never had.
    copy(&core, "unknown there").await;
    let found = Some(Share {
        found: true,
        ..Stay::of_another(1).copy(1).unwrap()
    });
    let refused = share_text(&mut remote, "found", found).await;
    assert_eq!(refused.as_deref(), Some(NEWER_COPY));
    assert_eq!(
        share_text(&mut remote, "last", theirs(5).copy(3)).await,
        None
    );
    assert_eq!(share_text(&mut remote, "found", found).await, None);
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
    // The user of this computer's pointer copies again, or someone else does.
    for ((format, payload), same) in contents
        .into_iter()
        .flat_map(|content| [true, false].map(|same| (content.clone(), same)))
    {
        let there = been_there(&core);
        let share = if same { there } else { Stay::of_another(1) };
        let request = Uuid::new_v4().to_string();
        let start = |request| Wire::FileStart {
            clipboard: Some(format.clone()),
            share: share.copy(1),
            request,
            name: "Clipboard".into(),
            bytes: 4,
        };
        remote.send(start(request.clone())).await;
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
        // There is no need to send the rest.
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: Some(error), .. }) if error == NEWER_COPY
        ));
        // It does not come back on the next switch either.
        remote.send(start("again".into())).await;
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
        share_text(&mut remote, "word", been_there(&core).copy(1)).await,
        None
    );
    // Not an echo: the user copied the word here, and the peer has moved on.
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    quiet(&mut remote).await;
    copy(&core, "word").await;
    let (sent, share) = answer_text(&mut remote, None).await;
    assert!(sent == "word" && share.is_some());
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
        reaches(&core, &peer.id, "delivered").await;
        assert_eq!(copy_status(&core, &peer.id).content, Some("text"));
    }
    control_came_home(&core);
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
    let stay = Stay::of_another(1);
    control_arrived(&core, &peer.id, None, Some(stay));
    let released = Some(Ended::Receiving {
        owes_clipboard: true,
    });
    control_released(&core, &peer.id, released);
    quiet(&mut remote).await;
    // Even when the app is slow to put it there.
    copy(&core, "from the visit").await;
    let (sent, share) = answer_text(&mut remote, None).await;
    assert_eq!(sent, "from the visit");
    assert!(stay.is_when(share.unwrap()));
    control_arrived(&core, &peer.id, None, Some(Stay::of_another(1)));
    copy(&core, "another").await;
    control_released(&core, &peer.id, released);
    assert_eq!(remote.take_text().await, "another");
    // The edge already took care of this one.
    let over_the_edge = Some(Ended::Receiving {
        owes_clipboard: false,
    });
    control_arrived(&core, &peer.id, None, Some(stay));
    copy(&core, "private").await;
    control_released(&core, &peer.id, over_the_edge);
    quiet(&mut remote).await;
}

#[tokio::test]
async fn return_control_accepts_the_copy_made_during_the_visit() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "copied before leaving").await;
    let departure = visit(&core, &peer.id);
    let Departure::Visit(token) = departure else {
        unreachable!()
    };
    let there = set_off(&core, &peer.id, token).unwrap();
    follow_clipboard(core.clone(), peer.id.clone(), departure);
    assert_eq!(remote.take_text().await, "copied before leaving");
    reaches(&core, &peer.id, "delivered").await;
    // Someone chose Return control on the peer.
    let stop = Wire::Flow {
        session: token,
        packet: FlowPacket::Stop,
    };
    remote.send(stop).await;
    assert_eq!(
        share_text(&mut remote, "copied there", there.copy(1)).await,
        None
    );
    copy(&core, "copied back here").await;
    assert_eq!(
        share_text(&mut remote, "too late", there.copy(2))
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
    reaches(&core, &peer.id, "delivered").await;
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
    remote.send(offer(been_there(&core).copy(1))).await;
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
        share_text(&mut remote, "fine", been_there(&core).copy(1)).await,
        None
    );
    assert_eq!(copy_status(&core, &peer.id).state, "delivered");
    // Text says so too, although the session itself answers that.
    core.data.lock().unwrap().settings.clipboard_enabled = false;
    let error = share_text(&mut remote, "off", been_there(&core).copy(1)).await;
    let status = copy_status(&core, &peer.id);
    assert_eq!((status.state, status.content), ("failed", Some("text")));
    assert!(error.is_some() && status.reason == error);
}

/// A receiving computer and two peers: its own pointer goes to the second.
async fn third_computer(protocol: u32) -> (tempfile::TempDir, Arc<Core>, Peer, TestPeer, TestPeer) {
    let (directory, core, second) = receiving_fixture();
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
    let b = connected_session(&core, &second, crate::link::PROTOCOL).await;
    let c = connected_session(&core, &third, protocol).await;
    (directory, core, third, b, c)
}

/// B's large copy is still on its way here. The user copies something newer
/// here and goes on to C.
#[tokio::test]
async fn the_transfer_of_another_computer_does_not_hold_back_a_newer_copy() {
    let (_directory, core, third, mut b, mut c) = third_computer(crate::link::PROTOCOL).await;
    let on_b = been_there(&core);
    let request = Uuid::new_v4().to_string();
    b.send(Wire::FileStart {
        clipboard: Some(ClipboardFormat::Files(vec![("big.bin".into(), 10)])),
        share: on_b.copy(1),
        request: request.clone(),
        name: "Clipboard".into(),
        bytes: 10,
    })
    .await;
    assert!(matches!(
        b.next().await,
        Some(Wire::Ack { error: None, .. })
    ));
    copy(&core, "newer").await;
    let departure = visit(&core, &third.id);
    follow_clipboard(core.clone(), third.id.clone(), departure);
    // B goes on sending for as long as it takes.
    assert_eq!(c.take_text().await, "newer");
}

/// 0.1.15 takes whatever comes, so it only gets what is there right away.
#[tokio::test]
async fn an_older_peer_does_not_get_copies_that_it_cannot_compare() {
    let (_directory, core, third, mut b, mut c) = third_computer(crate::link::CAPS_LOCK_SYNC).await;
    copy(&core, "older").await;
    let departure = visit(&core, &third.id);
    follow_clipboard(core.clone(), third.id.clone(), departure);
    assert_eq!(c.take_text().await, "older");
    // The app the user copied from needs a moment.
    copy(&core, "a slow app").await;
    assert_eq!(c.take_text().await, "a slow app");
    // The user has been working on C for a while and copied something there.
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(
        share_text(&mut b, "from b", Stay::of_another(1).copy(1)).await,
        None
    );
    copy(&core, "from the background").await;
    quiet(&mut c).await;
}

/// Another app keeps the clipboard open, and the user turns sharing off while
/// the copy waits for it.
#[tokio::test]
async fn revoking_while_the_write_waits_keeps_the_copy_out() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "mine").await;
    for share in [None, been_there(&core).copy(1)] {
        core.data.lock().unwrap().settings.clipboard_enabled = true;
        core.clipboard.when_free({
            let core = core.clone();
            move || core.data.lock().unwrap().settings.clipboard_enabled = false
        });
        let error = share_text(&mut remote, "theirs", share).await;
        assert!(error.unwrap().contains("permission"));
        assert_eq!(clipboard_text(&core).await, "mine");
    }
}

/// The clipboard only names copied files. The user goes back to the first
/// computer to correct one, and does not copy it again.
#[tokio::test]
async fn a_copied_file_that_was_edited_replaces_the_one_sent_before() {
    let (directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let file = directory.path().join("notes.txt");
    let mut copies = Vec::new();
    for content in ["one", "corrected"] {
        std::fs::write(&file, content).unwrap();
        if copies.is_empty() {
            core.clipboard
                .offer(vec![crate::clipboard::Content::Files(vec![file.clone()])]);
        }
        let departure = visit(&core, &peer.id);
        follow_clipboard(core.clone(), peer.id.clone(), departure);
        let Some(Wire::FileStart { request, share, .. }) = remote.next().await else {
            panic!("expected the file");
        };
        copies.push(share.unwrap().copy);
        let accept = Wire::Ack {
            request: request.clone(),
            error: None,
        };
        remote.send(accept).await;
        while !matches!(remote.next().await, Some(Wire::FileEnd { .. })) {}
        let done = Wire::Ack {
            request,
            error: None,
        };
        remote.send(done).await;
        reaches(&core, &peer.id, "delivered").await;
        come_home(&mut remote, departure).await;
    }
    assert!(copies[0] != copies[1], "the peer would keep the first one");
}

#[tokio::test]
async fn a_copy_turned_down_halfway_is_explained_here_too() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let request = Uuid::new_v4().to_string();
    remote
        .send(Wire::FileStart {
            clipboard: Some(ClipboardFormat::Text),
            share: been_there(&core).copy(1),
            request: request.clone(),
            name: "Clipboard".into(),
            bytes: 8,
        })
        .await;
    assert!(matches!(
        remote.next().await,
        Some(Wire::Ack { error: None, .. })
    ));
    core.data.lock().unwrap().peers[0]
        .peer
        .permissions
        .clipboard = false;
    let data = STANDARD.encode("half");
    remote.send(Wire::FileChunk { request, data }).await;
    let Some(Wire::Ack { error, .. }) = remote.next().await else {
        panic!("expected an answer");
    };
    let copies = core.clipboard_follow.copies();
    let status = copies.get(&peer.id).expect("a status");
    assert_eq!((status.direction, status.state), ("received", "failed"));
    assert!(error.is_some() && status.reason == error);
}

/// An automatic copy to the peer that failed for good, with the notice about it.
async fn failed_copy(core: &Arc<Core>, peer: &Peer, remote: &mut TestPeer) {
    copy(core, "refused").await;
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    let reason =
        "Clipboard sharing requires the global switch and this peer's clipboard permission.";
    answer_text(remote, Some(reason)).await;
    settle(|| !core.warnings.lock().unwrap().is_empty()).await;
    assert_eq!(copy_status(core, &peer.id).state, "failed");
}

#[tokio::test]
async fn sending_the_copy_by_hand_ends_the_notice_that_it_did_not_arrive() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    failed_copy(&core, &peer, &mut remote).await;
    // The person allows it there and uses Send clipboard.
    let sending = tokio::spawn({
        let (core, id) = (core.clone(), peer.id.clone());
        async move { send_clipboard(core, &id).await }
    });
    assert_eq!(answer_text(&mut remote, None).await.0, "refused");
    sending.await.unwrap().unwrap();
    assert!(core.warnings.lock().unwrap().is_empty());
    let copies = core.clipboard_follow.copies();
    assert_ne!(copies.get(&peer.id).map(|copy| copy.state), Some("failed"));
}

#[tokio::test]
async fn turning_flow_off_ends_the_notice_about_its_last_copy() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    failed_copy(&core, &peer, &mut remote).await;
    let status = crate::flow::configure(
        &core,
        &peer.id,
        false,
        FlowEdge::Right,
        FlowMode::Edge,
        0,
        true,
        false,
    )
    .await
    .unwrap();
    let shown = serde_json::to_value(status).unwrap();
    assert_ne!(shown["copies"][&peer.id]["state"], "failed");
}

/// Two people push their pointers across at the same time. Taking both copies
/// would swap the two clipboards.
#[tokio::test]
async fn copies_of_two_pointers_do_not_cross() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "mine").await;
    let departure = visit(&core, &peer.id);
    follow_clipboard(core.clone(), peer.id.clone(), departure);
    let Some(Wire::Clipboard { request, .. }) = remote.next().await else {
        panic!("expected the clipboard text");
    };
    let theirs = Stay::of_another(1).copy(1);
    assert_eq!(
        share_text(&mut remote, "theirs", theirs).await.as_deref(),
        Some(SHARING_OWN_CLIPBOARD)
    );
    // Once the peer has decided, it can offer what it kept.
    let kept = Some(NEWER_COPY.into());
    remote
        .send(Wire::Ack {
            request,
            error: kept,
        })
        .await;
    reaches(&core, &peer.id, "kept").await;
    assert_eq!(share_text(&mut remote, "theirs", theirs).await, None);
    assert_eq!(clipboard_text(&core).await, "theirs");
}

/// Reading a copy can move the change counter, as with Office on Windows. That
/// does not make an old copy one that the pointer that was here has made.
#[tokio::test]
async fn a_copy_that_is_only_rendered_now_is_still_an_old_one() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    core.clipboard.offer_on_demand(vec![text("a cell")]);
    control_arrived(&core, &peer.id, None, Some(Stay::of_another(1)));
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
    let (sent, share) = answer_text(&mut remote, None).await;
    assert!(sent == "a cell" && share.unwrap().found);
}

/// A large copy is still on its way when the user copies something else.
#[tokio::test]
async fn a_newer_copy_does_not_wait_for_the_rest_of_an_older_one() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, &"x".repeat(MAX_LONG_TEXT)).await;
    let departure = visit(&core, &peer.id);
    follow_clipboard(core.clone(), peer.id.clone(), departure);
    let Some(Wire::FileStart { request, .. }) = remote.next().await else {
        panic!("expected the long text");
    };
    remote
        .send(Wire::Ack {
            request,
            error: None,
        })
        .await;
    assert!(matches!(remote.next().await, Some(Wire::FileChunk { .. })));
    // An emptied clipboard has nothing else to offer, so this one goes on.
    core.clipboard.offer(vec![]);
    let mut chunks = 0;
    let last = loop {
        match remote.next().await {
            Some(Wire::FileChunk { .. }) => chunks += 1,
            last => break last,
        }
        if chunks == 200 {
            copy(&core, "newer").await;
        }
        // Shows that this computer is still there.
        if chunks % 20 == 0 {
            remote.send(Wire::Ping).await;
        }
    };
    assert!(chunks >= 200);
    assert!(matches!(last, Some(Wire::FileAbort { .. })));
    assert_eq!(remote.take_text().await, "newer");
    assert!(core.transfers.lock().unwrap().is_empty());
}

/// B's copy is on its way here, and the pointer goes on to C at once. The copy
/// that B's is about to replace here does not go there first.
#[tokio::test]
async fn a_copy_that_is_about_to_be_replaced_stays_here() {
    let (_directory, core, third, mut b, mut c) = third_computer(crate::link::PROTOCOL).await;
    copy(&core, "older").await;
    let share = been_there(&core).copy(1);
    let request = Uuid::new_v4().to_string();
    b.send(Wire::FileStart {
        clipboard: Some(ClipboardFormat::Text),
        share,
        request: request.clone(),
        name: "Clipboard".into(),
        bytes: 6,
    })
    .await;
    assert!(matches!(
        b.next().await,
        Some(Wire::Ack { error: None, .. })
    ));
    let departure = visit(&core, &third.id);
    follow_clipboard(core.clone(), third.id.clone(), departure);
    quiet(&mut c).await;
    b.send(Wire::FileChunk {
        request: request.clone(),
        data: STANDARD.encode("from b"),
    })
    .await;
    b.send(Wire::FileEnd { request }).await;
    assert_eq!(c.take_text().await, "from b");
}

/// A visit from its start to its return over the edge, with nothing set up by
/// hand. Linux cannot receive input.
#[cfg(windows)]
#[tokio::test]
async fn a_copy_made_during_a_visit_says_so() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    {
        let mut data = core.data.lock().unwrap();
        data.settings.input_enabled = true;
        data.peers[0].peer.permissions.input = true;
    }
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "from before").await;
    let pointer = Uuid::new_v4();
    for (number, copied) in [(1, None), (2, Some("made there"))] {
        let (token, stay) = (Uuid::new_v4(), Stay::by(pointer, number));
        remote
            .send(Wire::FlowStart {
                request: token.to_string(),
                session: Some(token),
                edge: FlowEdge::Left,
                entry: 1.0,
                clipboard: true,
                stay: Some(stay),
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        if let Some(copied) = copied {
            copy(&core, copied).await;
        }
        let packet = FlowPacket::Input {
            caps_lock: None,
            event: InputEvent::MoveBy { dx: 100, dy: 0 },
        };
        remote.send(packet.into_wire(Some(token))).await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Flow {
                packet: FlowPacket::Return { .. },
                ..
            })
        ));
        let (sent, share) = answer_text(&mut remote, None).await;
        let share = share.unwrap();
        assert_eq!(sent, copied.unwrap_or("from before"));
        assert_eq!(share.found, copied.is_none());
        assert_eq!(stay.is_when(share), copied.is_some());
        remote.send(FlowPacket::Stop.into_wire(Some(token))).await;
        remote.sync().await;
    }
}
