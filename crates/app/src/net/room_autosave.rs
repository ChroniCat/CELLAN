//! One setting per room. Only the host writes the original file. This control
//! channel carries no workbook edits, save acknowledgements or replayable outbox.
use super::{Cmd, Msg, Net, Ordering, RoomChange, RoomRoster, lock_unpoison, net_cursor};
use std::sync::{Arc, atomic::AtomicU8};

#[derive(Clone, Default)]
pub(super) struct RoomAutosave {
    state: Arc<AtomicU8>,
    shared: Arc<std::sync::atomic::AtomicBool>,
}

impl RoomAutosave {
    pub(super) fn value(&self) -> Option<bool> {
        match self.state.load(Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    pub(super) fn clear(&self) {
        self.state.store(0, Ordering::Release);
    }

    pub(super) fn set(&self, enabled: bool) {
        self.state.store(1 + u8::from(enabled), Ordering::Release);
    }

    pub(super) fn mark_shared(&self) {
        self.shared.store(true, Ordering::Release);
    }
}

impl RoomRoster {
    pub(super) fn request_room_autosave(
        &self,
        site: u32,
        conn: u64,
        enabled: bool,
        dispatch: &net_cursor::HostDispatchQueue<Cmd>,
    ) -> bool {
        // Capability registration precedes snapshot admission. Only the current
        // live connection can issue a request, and only after host initialization.
        self.peers.get(&site).is_some_and(|(id, ..)| *id == conn)
            && self.peer_has_cap(site, conn, |c| c.supports_room_autosave())
            && self.room_autosave.value() == Some(!enabled)
            && self.publish_room_autosave(enabled, dispatch)
    }

    /// The roster mutex serializes publication with finish_admit and with all
    /// other changes. Capture senders now so a reconnect cannot inherit old frames.
    fn publish_room_autosave(
        &self,
        enabled: bool,
        dispatch: &net_cursor::HostDispatchQueue<Cmd>,
    ) -> bool {
        if self.room_autosave.value() == Some(enabled) {
            return true;
        }
        let peers: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(&site, (id, tx, _))| {
                self.peer_has_cap(site, *id, |c| c.supports_room_autosave())
                    .then(|| tx.clone())
            })
            .collect();
        if !peers.is_empty() {
            let cmd = Cmd::Deliver(peers, RoomChange::Message(Msg::RoomAutosave { enabled }));
            let weight = super::cmd_estimated_bytes(&cmd);
            if !dispatch.push_bulk_weighted(cmd, weight) {
                return false;
            }
        }
        self.room_autosave.set(enabled);
        true
    }
}

impl Net {
    pub(crate) fn has_shared_autosave(&self) -> bool {
        self.room_autosave.shared.load(Ordering::Acquire)
    }

    pub(crate) fn update_solo_autosave(&self, enabled: bool) {
        if let Some(roster) = &self.host_roster {
            // Serialize changes of the personal default with the first admission,
            // even if the UI is still processing a different workbook.
            let room = lock_unpoison(roster);
            if !self.has_shared_autosave() {
                room.room_autosave.set(enabled);
            }
        }
    }

    pub(crate) fn room_autosave(&self) -> Option<bool> {
        self.room_autosave.value()
    }

    pub(crate) fn supports_room_autosave(&self) -> bool {
        self.is_live() && (self.hosting || self.room_autosave().is_some())
    }

    /// A host initializes or updates its own setting without a local echo.
    /// Guests wait for the authoritative broadcast before changing their UI.
    pub(crate) fn set_room_autosave(&self, enabled: bool) -> bool {
        let generation = self.connection_generation.load(Ordering::Acquire);
        if !self.supports_room_autosave() || self.host_closing_fence.load(Ordering::Acquire) {
            return false;
        }
        if self.hosting {
            let (Some(roster), Some(dispatch)) = (&self.host_roster, &self.host_dispatch) else {
                return false;
            };
            return lock_unpoison(roster).publish_room_autosave(enabled, dispatch);
        }
        // The generation-bound writer drops an unsent request after reconnect.
        let msg = Msg::RoomAutosaveReq {
            site: self.site,
            enabled,
        };
        self.cmd.send(Cmd::GuestStructure(generation, msg)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::integrity_tests::{raw_client_handshake, read_decoded_frame};
    use crate::net::tests::{host_for_test, op, wait_for};
    use crate::net::{NetEvent, join};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn guest(port: u16, site: u32) -> Net {
        join(
            site,
            format!("member-{site}"),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap()
    }

    fn expect(net: &Net, expected: bool) {
        assert!(
            wait_for(net, 8, |event| match event {
                NetEvent::RoomAutosave(value) => {
                    assert_eq!(*value, expected, "wrong state or order at {}", net.site);
                    true
                }
                NetEvent::Saved { .. } | NetEvent::SaveRequested { .. } =>
                    panic!("setting triggered a save"),
                _ => false,
            }),
            "missing setting at {}",
            net.site
        );
    }

    #[test]
    fn room_autosave_orders_all_members_and_replays_after_snapshot_and_reconnect() {
        let _env = crate::test_env::TestEnv::new("room-autosave-replay");
        let (host, port) = host_for_test(1, "Host", "doc", "pw");
        assert!(host.set_room_autosave(false));
        assert!(
            host.events
                .try_iter()
                .all(|e| !matches!(e, NetEvent::RoomAutosave(_)))
        );
        let first = guest(port, 2);
        expect(&first, false);
        assert!(host.has_shared_autosave());
        host.update_solo_autosave(true);
        assert_eq!(host.room_autosave(), Some(false));
        assert!(first.set_room_autosave(true));
        expect(&host, true);
        expect(&first, true);

        // Change the state while the late member has a captured snapshot but
        // no Welcome. Its introduction must arrive before the live change.
        let (captured, ready) = channel();
        let (resume, gate) = channel();
        *host.after_snapshot.lock().unwrap() = Some(Box::new(move || {
            captured.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        let late = guest(port, 3);
        ready.recv_timeout(Duration::from_secs(8)).unwrap();
        assert!(!late.set_room_autosave(false));
        assert!(first.set_room_autosave(false));
        expect(&host, false);
        expect(&first, false);
        resume.send(()).unwrap();
        expect(&late, true);
        expect(&late, false);

        assert!(late.set_room_autosave(true));
        for n in [&host, &first, &late] {
            expect(n, true);
            assert_eq!(n.room_autosave(), Some(true));
        }
        first.disconnect_socket_for_test();
        assert!(wait_for(&first, 5, |e| matches!(
            e,
            NetEvent::Disconnected(_)
        )));
        assert!(!first.set_room_autosave(false));
        assert!(host.set_room_autosave(false));
        expect(&late, false);
        expect(&first, false);
        assert_eq!(first.room_autosave(), Some(false));
        assert!(!host.has_pending_host_writes());
    }

    #[test]
    fn room_autosave_excludes_legacy_connections_and_stale_requests() {
        let _env = crate::test_env::TestEnv::new("room-autosave-mixed");
        let (host, port) = host_for_test(1, "Host", "doc", "pw");
        assert!(host.set_room_autosave(false));
        let (mut writer, mut reader, mut session, welcome) =
            raw_client_handshake(port, 2, "Legacy", "pw", "legacy-2", false);
        assert!(matches!(welcome, Msg::Welcome { .. }));
        let current = guest(port, 3);
        expect(&current, false);
        {
            let roster = host.host_roster.as_ref().unwrap().lock().unwrap();
            let conn = roster.peers[&3].0;
            let dispatch = host.host_dispatch.as_ref().unwrap();
            assert!(!roster.request_room_autosave(3, conn + 1, true, dispatch));
            assert!(!roster.request_room_autosave(2, roster.peers[&2].0, true, dispatch));
        }
        // Neither an old connection nor a mismatched sender may change the state.
        // A following SaveReq is a same-stream barrier, not a timed absence check.
        for msg in [
            Msg::RoomAutosaveReq {
                site: 2,
                enabled: true,
            },
            Msg::RoomAutosaveReq {
                site: 3,
                enabled: true,
            },
            Msg::SaveReq { site: 2 },
        ] {
            let frame = session.seal(&serde_json::to_string(&msg).unwrap());
            crate::net::write_line(&mut writer, &frame).unwrap();
        }
        assert!(wait_for(&host, 5, |e| matches!(
            e,
            NetEvent::SaveRequested { site: 2, .. }
        )));
        assert_eq!(host.room_autosave(), Some(false));
        assert!(current.set_room_autosave(true));
        expect(&host, true);
        expect(&current, true);
        host.broadcast_op(op(0, 1.0, 1, 1));
        loop {
            match read_decoded_frame(&mut reader, &mut session, false).2 {
                Msg::RoomAutosave { .. } => panic!("sent unnegotiated control frame"),
                Msg::Op(_) | Msg::Ops { .. } => break,
                _ => {}
            }
        }
    }
}
