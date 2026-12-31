//! Comprehensive Real-TCP E2E tests for the Collaborative Binary Media Channel
//! (introduced in Protocol Gen 9, active through current `PROTOCOL_GEN_CURRENT`):
//! 1. 660+ pictures (>27 MiB) remote invite sync & Save-As package integrity (M10).
//! 2. Shared-drive zero-network-media fast path + incremental 1-asset pull on new photo (M7/M10).
//! 3. Viewport-first priority + background full backfill + ImgCache non-poisoning while loading (M7).
//! 4. Hash dedup + TestEnv-isolated disk cache hit on reconnect (0 redundant network pulls) (M9/M10).
//! 5. Live cell edits & edit locks converging under >25 MiB media streaming + zero UI-thread pivot_sync I/O (M7).
//! 6. Save-As completeness guard (deferred auto-resume + disconnected fail-closed + CSV unblocked) & failover strip guard (M10).
//! 7. Host security whitelist (`MediaError::Unauthorized`) + invalid-probe rate limit over raw TCP (M10).
//! 8. M9 lifecycle cleanup: stale `conn_gen` fencing, tab leave cancellation, parked-tab background backfill, 0 leaked workers.
//! 9. Current-gen (`PROTOCOL_GEN_CURRENT`) binary media channel + retired Gen 7/8 peer & host refusal.
//! 10. DISPIMG (`cell_images`) binary media-channel backfill + shared-drive zero-transfer fast path.
//! 11. Valid decodable PNG end-to-end sync + real grid image rendering + save/reopen pixel verification.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sheetcore::cell_images::CellImage;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pic::{MediaDigest, Picture};
use sheetcore::sync::{COMPACT_TAG_MEDIA_CHUNK, COMPACT_TAG_MEDIA_ERROR, MediaErrorCode, Msg};
use sheetcore::tx::CanvasObjectsPatch;

use crate::collab_media::{GuestMediaCache, MediaPriority, RemotePartState};
use crate::{SheetApp, net, session_lock};

// Valid 1x1 RGBA solid-red PNG (verified decodable by `image::load_from_memory`).
const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0,
    0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// Generate deterministic synthetic random-payload bytes for bulk transport / SHA-256 / size-cap
/// stress tests (low compressibility; NOT intended for image pixel decoding — use
/// [`make_valid_decodable_png`] whenever testing real PNG decode or grid image rendering).
fn make_unique_png_payload(seed: u64, size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size.max(PNG_1X1.len()));
    out.extend_from_slice(PNG_1X1);
    let mut state = seed
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0xD1B5_4A32_D192_ED03);
    while out.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        let take = (size - out.len()).min(8);
        out.extend_from_slice(&bytes[..take]);
    }
    out
}

/// Encode a genuinely decodable RGBA PNG of `(width, height)` filled with `rgba` and verify it
/// decodes cleanly via `image::load_from_memory`.
fn make_valid_decodable_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("encode valid PNG fixture");
    let decoded = image::load_from_memory(&bytes)
        .expect("valid PNG fixture must decode")
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (width, height));
    assert_eq!(decoded.get_pixel(0, 0).0, rgba);
    bytes
}

fn make_picture(part: &str, name: &str, row: u32, payload: Vec<u8>) -> Picture {
    Picture {
        rect: (row, 1, row + 2, 3),
        off: [0, 0, 120_000, 120_000],
        part: part.into(),
        data: Some(Arc::new(payload)),
        ext: "png".into(),
        name: name.into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    }
}

fn make_app_with_wb(wb: Workbook, name: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.my_name = name.into();
    app.wb = wb;
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app
}

fn make_invite_guest(invite: &str, name: &str) -> Box<SheetApp> {
    let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    guest.workspace.show_start = true;
    guest.workspace.has_open_workbook = false;
    guest.app.my_name = name.into();
    guest.dialogs.collab_chart_app.join_addr = invite.into();
    guest.join_shared();
    guest
}

fn poll_until(
    apps: &mut [&mut SheetApp],
    timeout_secs: u64,
    desc: &str,
    mut cond: impl FnMut(&mut [&mut SheetApp]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        for app in apps.iter_mut() {
            app.poll_net();
            app.poll_save();
        }
        if cond(apps) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for: {desc}; statuses={:?}",
            apps.iter().map(|a| a.status.as_str()).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct RawPeerConn {
    r: BufReader<TcpStream>,
    w: BufWriter<TcpStream>,
    sess: sheetcore::wire::Session,
    binary_v3: bool,
    compact_v3: bool,
    use_lz4: bool,
    use_compact_v8: bool,
    welcome: Msg,
}

impl RawPeerConn {
    fn connect(
        port: u16,
        site: u32,
        name: &str,
        doc: &str,
        pw: &str,
        protocol_gen: u16,
        min_protocol_gen: u16,
        binary_v3: bool,
        compact_v3: bool,
    ) -> Result<Self, Msg> {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect raw peer");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut w = BufWriter::new(stream.try_clone().unwrap());
        let mut r = BufReader::new(stream);
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let Msg::ChallengeSalt {
            nonce,
            salt,
            room_salt,
            ..
        } = serde_json::from_str::<Msg>(ch_line.trim()).expect("ChallengeSalt")
        else {
            panic!("expected ChallengeSalt, got {ch_line}");
        };
        let raw_salt = sheetcore::wire::b64_decode(&salt).unwrap();
        let room_raw = sheetcore::wire::b64_decode(&room_salt).unwrap();
        let rk = sheetcore::wire::RoomKey::derive(pw, &room_raw);
        let mut sess = sheetcore::wire::Session::client_side(&rk, &raw_salt);
        let hello = Msg::Hello {
            site,
            name: name.into(),
            doc: doc.into(),
            proof: rk.proof(nonce),
            auth: format!("media-raw-{site}"),
            protocol_gen,
            min_protocol_gen,
            style_wire_version: 0,
            axis_structural_version: 0,
            row_height_wire_version: 0,
            chart_filter_version: 0,
            cell_float_version: 0,
            base_hash: String::new(),
            cell_shifts: true,
            room_tx: true,
            full_tx_overlay: true,
            conditional_paste: true,
            reorder_tx: true,
            table_image_sync: true,
            sort_permutation: true,
            palette_styles: true,
            resume_room: String::new(),
            resume_watermark: 0,
            resume_struct_rev: 0,
            binary_v3,
            compact_v3,
            overlay_unicode_labels: true,
            pivot_sync: true,
            validation_sync: true,
            table_filter_sync: true,
        };
        let mut line = sess.seal(&serde_json::to_string(&hello).unwrap());
        line.push('\n');
        w.write_all(line.as_bytes()).unwrap();
        w.flush().unwrap();

        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        let plain = sess.open(resp_line.trim()).expect("open handshake reply");
        let reply: Msg = serde_json::from_str(&plain).expect("parse handshake reply");
        let (neg_bin, neg_compact) = match &reply {
            Msg::Welcome {
                binary_v3,
                compact_v3,
                ..
            } => (*binary_v3, *compact_v3),
            other => return Err(other.clone()),
        };
        let use_lz4 = protocol_gen >= sheetcore::sync::PROTOCOL_GEN_COMPACT_PERF_V8 && neg_bin;
        let use_compact_v8 = use_lz4 && neg_compact;
        Ok(Self {
            r,
            w,
            sess,
            binary_v3: neg_bin,
            compact_v3: neg_compact,
            use_lz4,
            use_compact_v8,
            welcome: reply,
        })
    }

    fn read_frame(&mut self) -> (Option<u8>, Option<u8>, Msg) {
        let first = loop {
            match self.r.fill_buf() {
                Ok(b) if !b.is_empty() => break b[0],
                Ok(_) => panic!("unexpected EOF reading frame"),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("read frame peek error: {e}"),
            }
        };
        if self.binary_v3 && first == sheetcore::wire::BINARY_V3_MAGIC {
            self.r.consume(1);
            let mut len_buf = [0u8; 4];
            std::io::Read::read_exact(&mut self.r, &mut len_buf).expect("read v3 frame len");
            let len = u32::from_le_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            std::io::Read::read_exact(&mut self.r, &mut body).expect("read v3 frame body");
            let flags = body[0];
            match self
                .sess
                .open_binary_frame_owned(body)
                .expect("open v3 frame")
            {
                sheetcore::wire::DecodedWireFrame::Text(plain) => {
                    let msg: Msg = serde_json::from_str(&plain).expect("parse v3 json");
                    (Some(flags), None, msg)
                }
                sheetcore::wire::DecodedWireFrame::Compact(raw) => {
                    let tag = raw.first().copied();
                    let msg = sheetcore::sync::decode_msg_compact(&raw).expect("decode compact");
                    (Some(flags), tag, msg)
                }
            }
        } else {
            let mut line = String::new();
            self.r.read_line(&mut line).expect("read v2 line");
            let plain = self.sess.open(line.trim()).expect("open v2 line");
            let msg: Msg = serde_json::from_str(&plain).expect("parse v2 json");
            (None, None, msg)
        }
    }

    fn send_msg(&mut self, msg: &Msg) {
        let codec = if self.use_lz4 {
            sheetcore::wire::WireCompression::Lz4
        } else {
            sheetcore::wire::WireCompression::Deflate
        };
        if self.binary_v3 && self.compact_v3 {
            let raw = sheetcore::sync::encode_msg_compact_for_gen(msg, self.use_compact_v8);
            let mut scratch = Vec::new();
            self.sess
                .seal_compact_binary_with_codec_into(&raw, codec, &mut scratch);
            self.w.write_all(&scratch).unwrap();
            self.w.flush().unwrap();
        } else if self.binary_v3 {
            let plain = serde_json::to_string(msg).unwrap();
            let mut scratch = Vec::new();
            self.sess
                .seal_binary_with_codec_into(&plain, codec, &mut scratch);
            self.w.write_all(&scratch).unwrap();
            self.w.flush().unwrap();
        } else {
            let mut line = self.sess.seal(&serde_json::to_string(msg).unwrap());
            line.push('\n');
            self.w.write_all(line.as_bytes()).unwrap();
            self.w.flush().unwrap();
        }
    }
}

#[test]
fn collab_media_660_pictures_over_24mb_remote_invite_sync_and_save_as() {
    let env = crate::test_env::TestEnv::new("collab-media-660-over-24mb");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    const COUNT: usize = 660;
    const PIC_BYTES: usize = 42 * 1024; // 660 * 42 KiB ~= 27.7 MiB (> old 24 MiB cap & > 512 entries)
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("多图库存台账".into()),
            formula: None,
        },
    );
    let mut expected_digests = Vec::with_capacity(COUNT);
    for i in 0..COUNT {
        let payload = make_unique_png_payload(1000 + i as u64, PIC_BYTES);
        expected_digests.push(MediaDigest::of_bytes(&payload));
        let part = format!("xl/media/pic_{i:04}.png");
        wb.sheets[0]
            .pictures
            .push(make_picture(&part, &format!("图{i}"), (i as u32) * 3, payload));
    }
    wb.sheets[0].pictures_dirty = true;

    let host_path = env.path("host_660_pics.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).expect("save 660-pic host xlsx");
    let loaded_host = sheetcore::xlsx::load(&host_path).expect("reload 660-pic host xlsx");
    assert_eq!(loaded_host.sheet(0).pictures.len(), COUNT);
    assert!(loaded_host.sheet(0).pictures.iter().all(|p| p.data.is_none()));

    let mut host = make_app_with_wb(loaded_host, "Host660");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("host_660_pics.xlsx", &addr.unwrap(), &secret);

    let mut guest = make_invite_guest(&invite, "Guest660");
    poll_until(
        &mut [&mut host, &mut guest],
        30,
        "guest joins 660-picture room with lightweight manifest",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert_eq!(
        guest.wb.sheet(0).pictures.len(),
        COUNT,
        "all 660 picture descriptors must arrive via lightweight metadata+manifest overlay"
    );
    assert!(
        guest
            .doc
            .load
            .notice
            .as_ref()
            .is_none_or(|n| n.tag != Some("collab_skipped_pictures")),
        "660 pictures (>27 MiB) must have skipped_pictures == 0 under the binary media channel"
    );
    assert!(guest.doc.collab.media.is_active());
    assert!(guest.doc.collab.media.conn_gen() > 0);

    poll_until(
        &mut [&mut host, &mut guest],
        60,
        "all 660 remote pictures finish binary media-channel hydration",
        |p| {
            !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.iter().all(|pic| pic.data.is_some())
        },
    );
    assert_eq!(guest.doc.collab.media.failed_count(), 0);
    for (idx, (pic, want)) in guest
        .wb
        .sheet(0)
        .pictures
        .iter()
        .zip(expected_digests.iter())
        .enumerate()
    {
        let data = pic.data.as_ref().expect("hydrated picture bytes");
        assert_eq!(
            MediaDigest::of_bytes(data),
            *want,
            "picture {idx} SHA-256 mismatch after binary media sync"
        );
    }

    let guest_copy = env.path("guest_660_copy.xlsx");
    sheetcore::xlsx::save_atomic(&guest_copy, &guest.wb).expect("guest Save-As 660 pictures");
    sheetcore::xlsx::verify_saved_package(&guest_copy)
        .expect("saved 660-picture guest copy must pass verify_saved_package");
    let reopened = sheetcore::xlsx::load(&guest_copy).expect("reopen guest 660-pic copy");
    assert_eq!(reopened.sheet(0).pictures.len(), COUNT);
    for idx in [0usize, 1, 329, 658, 659] {
        let part = &reopened.sheet(0).pictures[idx].part;
        let saved_bytes =
            sheetcore::pic::read_part(&guest_copy, part).expect("read saved picture part");
        assert_eq!(
            MediaDigest::of_bytes(&saved_bytes),
            expected_digests[idx],
            "reopened picture {idx} must match original SHA-256"
        );
    }

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_shared_drive_zero_transfer_and_incremental_new_picture_pull() {
    let env = crate::test_env::TestEnv::new("collab-media-shared-zero-xfer");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    for i in 0..20usize {
        wb.sheets[0].pictures.push(make_picture(
            &format!("xl/media/shared_{i:02}.png"),
            &format!("共享图{i}"),
            (i as u32) * 3,
            make_unique_png_payload(2000 + i as u64, 64 * 1024),
        ));
    }
    wb.sheets[0].pictures_dirty = true;

    let shared_path = env.path("shared_drive_pics.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "HostShared");
    host.start_host();
    let info = session_lock::read(&shared_path).expect("host lock card");

    // 1. Disk-backed peer opening the same shared-drive file pulls ZERO network media.
    let mut peer1 = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "PeerShared1");
    peer1.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut peer1],
        15,
        "shared-drive peer1 joins and settles",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
        },
    );
    assert_eq!(
        peer1.doc.collab.media.network_requests_sent, 0,
        "shared-drive peer with identical local parts must issue 0 network media requests"
    );
    assert_eq!(peer1.wb.sheet(0).pictures.len(), 20);
    assert!(
        peer1.wb.sheet(0).pictures.iter().all(|p| p.data.is_none()),
        "shared-drive peer must keep local disk-backed pictures lazy (data == None)"
    );

    // 2. Host adds 1 new in-memory picture via live RoomTx; a second disk-backed peer joining
    //    from the older on-disk file (20 parts) must pull ONLY that 1 new digest!
    let new_bytes = make_unique_png_payload(9999, 48 * 1024);
    let new_digest = MediaDigest::of_bytes(&new_bytes);
    let mut next_pics = host.wb.sheet(0).pictures.to_vec();
    next_pics.push(make_picture(
        "xl/media/new_live_photo.png",
        "新增实拍",
        70,
        new_bytes.clone(),
    ));
    let patch = CanvasObjectsPatch::prepare_pictures(
        &host.wb,
        0,
        &next_pics,
        Vec::new(),
        "插入新增实拍",
    )
    .expect("prepare new picture patch");
    host.submit_canvas_objects_in_room(patch)
        .expect("commit host new picture");
    poll_until(
        &mut [&mut host, &mut peer1],
        10,
        "live new picture converges to host & peer1",
        |p| p[0].wb.sheet(0).pictures.len() == 21 && p[1].wb.sheet(0).pictures.len() == 21,
    );

    // Second shared-drive peer opens the original 20-pic file from disk and joins the room.
    let mut peer2 = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "PeerShared2");
    peer2.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut peer1, &mut peer2],
        15,
        "shared-drive peer2 pulls only the 1 new in-memory picture",
        |p| {
            p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && !p[2].doc.collab.media.has_pending()
                && p[2].wb.sheet(0).pictures.len() == 21
                && p[2].wb.sheet(0).pictures[20].data.is_some()
        },
    );
    assert_eq!(
        peer2.doc.collab.media.network_requests_sent, 1,
        "shared-drive peer2 must pull ONLY the 1 newly added in-memory digest, not the 20 local parts"
    );
    assert!(
        peer2.wb.sheet(0).pictures[..20]
            .iter()
            .all(|p| p.data.is_none()),
        "existing 20 disk-backed pictures on peer2 must stay lazy"
    );
    assert_eq!(
        MediaDigest::of_bytes(peer2.wb.sheet(0).pictures[20].data.as_ref().unwrap()),
        new_digest
    );

    peer2.leave_session();
    peer1.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_viewport_first_priority_and_img_cache_never_poisoned_while_loading() {
    let env = crate::test_env::TestEnv::new("collab-media-viewport-placeholder");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    let mut digests = Vec::new();
    for i in 0..16usize {
        let bytes = make_unique_png_payload(3000 + i as u64, 96 * 1024);
        digests.push(MediaDigest::of_bytes(&bytes).sha256);
        wb.sheets[0].pictures.push(make_picture(
            &format!("xl/media/vp_{i:02}.png"),
            &format!("视口图{i}"),
            (i as u32) * 100,
            bytes,
        ));
    }
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("viewport_pics.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    // Unit-level exact ordering check on GuestMediaState scheduler:
    // marking pic #15 as Viewport dispatches it strictly before Background pics #0..#14.
    let mut sched = crate::collab_media::GuestMediaState::default();
    let refs: Vec<_> = (0..16usize)
        .map(|i| crate::collab_media::ManifestPictureRef {
            part: format!("xl/media/vp_{i:02}.png"),
            sha256: digests[i],
            byte_len: 96 * 1024,
            needs_fetch: true,
        })
        .collect();
    sched.reset_from_manifest(1, true, refs, Vec::new(), false);
    assert_eq!(
        sched.part_state("xl/media/vp_15.png"),
        RemotePartState::Loading(digests[15])
    );
    sched.mark_viewport_digest(digests[15]);
    let batch = sched.next_requests_to_dispatch(Instant::now(), 1);
    assert_eq!(batch.len(), 1);
    assert_eq!(
        batch[0].sha256, digests[15],
        "viewport-marked picture #15 must dispatch ahead of earlier background pictures"
    );
    assert_eq!(batch[0].priority, MediaPriority::Viewport);

    // Real TCP room: verify loading placeholder state never poisons ImgCache and all 16 hydrate cleanly.
    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostVP");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("viewport_pics.xlsx", &addr.unwrap(), &secret);

    let mut guest = make_invite_guest(&invite, "GuestVP");
    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "guest joins viewport-priority room",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    assert_eq!(guest.wb.sheet(0).pictures.len(), 16);

    // Promote picture #15 as viewport-visible while streaming, and verify ImgCache is NOT poisoned.
    if let RemotePartState::Loading(sha15) =
        guest.doc.collab.media.part_state(&guest.wb.sheet(0).pictures[15].part)
    {
        guest.doc.collab.media.mark_viewport_digest(sha15);
    }
    assert!(
        !guest.caches.img_cache.has_failed_entries_for_test(),
        "ImgCache must never be poisoned with Failed entries while remote pictures are loading"
    );

    poll_until(
        &mut [&mut host, &mut guest],
        20,
        "all 16 pictures finish viewport + background backfill",
        |p| {
            !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.iter().all(|pic| pic.data.is_some())
        },
    );
    for (idx, pic) in guest.wb.sheet(0).pictures.iter().enumerate() {
        assert_eq!(
            MediaDigest::of_bytes(pic.data.as_ref().unwrap()).sha256,
            digests[idx]
        );
    }
    // Verify content-digest texture cache key lookup is populated for hydrated parts.
    assert_eq!(
        guest
            .doc
            .collab
            .media
            .digest_for_part(&guest.wb.sheet(0).pictures[15].part),
        Some(digests[15])
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_hash_dedup_and_test_env_disk_cache_hit_on_reconnect() {
    let env = crate::test_env::TestEnv::new("collab-media-dedup-disk-cache");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // Also exercise GuestMediaCache::with_limits + disk() under TestEnv isolation.
    let probe_cache = GuestMediaCache::with_limits(
        1024 * 1024,
        16,
        env.path("custom-media-cache"),
        2 * 1024 * 1024,
        32,
    );
    let sample = Arc::new(make_unique_png_payload(4000, 4096));
    let sample_sha = MediaDigest::of_bytes(&sample).sha256;
    probe_cache.put(sample_sha, Arc::clone(&sample), true);
    assert!(probe_cache.disk().entry_path(&sample_sha).exists());
    probe_cache.clear_ram();
    assert_eq!(
        probe_cache
            .get_verified(&sample_sha, Some(sample.len() as u64))
            .as_deref(),
        Some(&*sample)
    );

    // 6 floating pictures sharing only 3 unique SHA-256 payloads (each duplicated twice).
    let payloads: Vec<Vec<u8>> = (0..3u64)
        .map(|k| make_unique_png_payload(4100 + k, 32 * 1024))
        .collect();
    let mut wb = Workbook::new_blank();
    for i in 0..6usize {
        wb.sheets[0].pictures.push(make_picture(
            &format!("xl/media/dup_{i}.png"),
            &format!("重复图{i}"),
            (i as u32) * 4,
            payloads[i % 3].clone(),
        ));
    }
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("dedup_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostDedup");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("dedup_host.xlsx", &addr.unwrap(), &secret);

    // Guest 1: pulls ONLY 3 unique digests over the network (dedup across 6 pictures) & warms TestEnv disk cache.
    let mut guest1 = make_invite_guest(&invite, "GuestDedup1");
    poll_until(
        &mut [&mut host, &mut guest1],
        15,
        "guest1 hydrates all 6 pictures from 3 deduplicated network requests",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.len() == 6
                && p[1].wb.sheet(0).pictures.iter().all(|pic| pic.data.is_some())
        },
    );
    assert_eq!(
        guest1.doc.collab.media.network_requests_sent, 3,
        "identical SHA-256 across 6 pictures must trigger exactly 3 network requests"
    );
    // Verify blobs landed strictly inside TestEnv's isolated LOCALAPPDATA media-cache!
    let cache_dir = crate::debug_flags::app_dir().join("media-cache");
    assert!(
        cache_dir.starts_with(env.root()),
        "media disk cache MUST stay isolated under TestEnv root: {cache_dir:?}"
    );
    for payload in &payloads {
        let sha = MediaDigest::of_bytes(payload).sha256;
        assert!(
            guest1
                .net
                .as_ref()
                .unwrap()
                .guest_media_cache()
                .disk()
                .entry_path(&sha)
                .exists(),
            "fetched blob must be persisted in TestEnv disk cache"
        );
    }
    guest1.leave_session();

    // Guest 2 (fresh SheetApp, empty RAM LRU, same TestEnv disk cache): ZERO network pulls!
    let mut guest2 = make_invite_guest(&invite, "GuestDedup2");
    poll_until(
        &mut [&mut host, &mut guest2],
        15,
        "guest2 hydrates all 6 pictures from TestEnv disk cache with 0 network pulls",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.len() == 6
                && p[1].wb.sheet(0).pictures.iter().all(|pic| pic.data.is_some())
        },
    );
    assert_eq!(
        guest2.doc.collab.media.cache_hits, 3,
        "rejoining guest must hit TestEnv disk cache for all 3 unique digests"
    );
    assert_eq!(
        guest2.doc.collab.media.network_requests_sent, 0,
        "rejoining guest with warm TestEnv disk cache must issue 0 redundant network pulls"
    );
    for (i, pic) in guest2.wb.sheet(0).pictures.iter().enumerate() {
        assert_eq!(
            pic.data.as_deref(),
            Some(&payloads[i % 3]),
            "cache-hydrated picture {i} must match exact bytes"
        );
    }

    guest2.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_live_edits_converge_under_heavy_media_transfer_and_pivot_sync_zero_ui_io() {
    // 1. Structural M7 check: pivot_sync.rs must never synchronously capture overlays on the UI thread.
    let pivot_sync_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/collaboration/pivot_sync.rs"),
    )
    .expect("read pivot_sync.rs");
    assert!(
        !pivot_sync_src.contains("CellShiftOverlay::capture("),
        "pivot_sync.rs must not invoke UI-thread CellShiftOverlay::capture()"
    );

    // 2. Heavy (>25 MiB) media transfer concurrent with live cell edits & edit locks.
    let env = crate::test_env::TestEnv::new("collab-media-live-edit-latency");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    const COUNT: usize = 40;
    const PIC_BYTES: usize = 650 * 1024; // 40 * 650 KiB ~= 26 MiB
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: None,
        },
    );
    for i in 0..COUNT {
        wb.sheets[0].pictures.push(make_picture(
            &format!("xl/media/heavy_{i:02}.png"),
            &format!("重图{i}"),
            (i as u32) * 4,
            make_unique_png_payload(5000 + i as u64, PIC_BYTES),
        ));
    }
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("heavy_26mb_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostHeavy");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("heavy_26mb_host.xlsx", &addr.unwrap(), &secret);

    let mut guest = make_invite_guest(&invite, "GuestHeavy");
    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "guest joins heavy 26 MiB room",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // Immediately execute live edits + lock acquisition while background media is streaming!
    let t_edit = Instant::now();
    host.sel = (1, 0);
    host.sel_end = (1, 0);
    host.begin_edit(Some("999".into()));
    assert!(host.commit_edit(None));

    guest.sel = (2, 0);
    guest.sel_end = (2, 0);
    guest.begin_edit(Some("live-under-load".into()));
    poll_until(
        &mut [&mut host, &mut guest],
        10,
        "live host edit & guest lock converge while heavy media streams",
        |p| {
            p[1].wb.sheet(0).value(1, 0) == Value::Number(999.0)
                && p[0].doc.collab.locks.is_locked_by_other(0, 2, 0, 1)
        },
    );
    assert!(guest.commit_edit(None));
    poll_until(
        &mut [&mut host, &mut guest],
        10,
        "guest live edit commits to host while heavy media streams",
        |p| p[0].wb.sheet(0).value(2, 0) == Value::Text("live-under-load".into()),
    );
    assert!(
        t_edit.elapsed() < Duration::from_secs(5),
        "live edits must not stall behind heavy media streaming: {:?}",
        t_edit.elapsed()
    );

    // All 40 heavy pictures still complete cleanly afterwards.
    poll_until(
        &mut [&mut host, &mut guest],
        45,
        "all 40 heavy pictures finish streaming after live edits",
        |p| {
            !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.iter().all(|pic| pic.data.is_some())
        },
    );
    assert_eq!(guest.doc.collab.media.failed_count(), 0);

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_save_as_completeness_guard_and_failover_strip_guard() {
    let env = crate::test_env::TestEnv::new("collab-media-saveas-failover-guard");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("合同编号".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(2026.0),
            formula: None,
        },
    );
    let mut want_digests = Vec::new();
    for i in 0..8usize {
        let payload = make_unique_png_payload(6000 + i as u64, 180 * 1024);
        want_digests.push(MediaDigest::of_bytes(&payload));
        wb.sheets[0].pictures.push(make_picture(
            &format!("xl/media/guard_{i}.png"),
            &format!("附件{i}"),
            (i as u32) * 3,
            payload,
        ));
    }
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("guard_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostGuard");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("guard_host.xlsx", &addr.unwrap(), &secret);

    let mut guest = make_invite_guest(&invite, "GuestGuard");
    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "guest joins guard room",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );

    // Simulate an incomplete remote state (clear bytes on picture 0 & mark pending if already fast-hydrated).
    if !guest.doc.collab.media.has_pending() {
        let p0 = guest.wb.sheet(0).pictures[0].part.clone();
        let sha0 = want_digests[0].sha256;
        let len0 = want_digests[0].byte_len;
        guest.wb.sheet_mut(0).pictures[0].data = None;
        guest.doc.collab.media.reset_from_manifest(
            guest.net.as_ref().unwrap().connection_generation(),
            true,
            vec![crate::collab_media::ManifestPictureRef {
                part: p0,
                sha256: sha0,
                byte_len: len0,
                needs_fetch: true,
            }],
            Vec::new(),
            false,
        );
    }

    // 1. Defense-in-depth in start_document_save_to MUST reject incomplete remote workbook!
    let blocked_path = env.path("must_not_exist_incomplete.xlsx");
    let target_blocked = sheetcore::xlsx::SaveTarget::new_file(&blocked_path).unwrap();
    let direct_err = crate::doc_io::save::start_document_save_to(
        &mut guest.wb,
        &mut guest.tasks,
        guest.doc.load.load_diag.as_ref(),
        true,
        &[],
        None,
        guest.doc_gen,
        None,
        Some(target_blocked),
        None,
    )
    .expect_err("start_document_save_to must refuse saving incomplete remote workbook");
    assert!(
        direct_err.contains("远端图片"),
        "unexpected incomplete-save error: {direct_err}"
    );
    assert!(
        !blocked_path.exists(),
        "refused incomplete Save-As must not leave any file on disk"
    );

    // 2. CSV export remains completely unblocked even while remote pictures are pending!
    let csv_path = env.path("guest_export.csv");
    let csv_target = sheetcore::xlsx::SaveTarget::new_file(&csv_path)
        .unwrap()
        .resolve()
        .unwrap();
    sheetcore::csv::CsvExportSnapshot::capture(&guest.wb, 0, false)
        .write_to_target(&csv_target, ',', sheetcore::csv::Encoding::Utf8, true)
        .expect("CSV export must remain unblocked while remote pictures download");
    assert!(csv_path.exists());

    // 3. Deferred Save-As queued while media is pending promotes to Urgent and auto-saves on completion!
    let deferred_path = env.path("guest_deferred_complete.xlsx");
    let target_deferred = sheetcore::xlsx::SaveTarget::new_file(&deferred_path).unwrap();
    guest
        .doc
        .collab
        .media
        .queue_save_after_media(guest.doc_uid, true, Some(target_deferred));
    assert!(guest.doc.collab.media.has_deferred_save());

    poll_until(
        &mut [&mut host, &mut guest],
        25,
        "deferred Save-As auto-completes once all remote media hydrate",
        |p| {
            !p[1].doc.collab.media.has_pending()
                && !p[1].doc.collab.media.has_deferred_save()
                && p[1].tasks.saving.is_none()
                && deferred_path.exists()
        },
    );
    sheetcore::xlsx::verify_saved_package(&deferred_path)
        .expect("auto-resumed Save-As package must pass verify_saved_package");
    let reopened = sheetcore::xlsx::load(&deferred_path).unwrap();
    assert_eq!(reopened.sheet(0).pictures.len(), 8);
    assert_eq!(
        MediaDigest::of_bytes(
            &sheetcore::pic::read_part(&deferred_path, &reopened.sheet(0).pictures[0].part).unwrap()
        ),
        want_digests[0]
    );

    // 4. Disconnected fail-closed Save-As guard: remote guest with unhydrated picture after disconnect.
    guest.leave_session();
    let mut disconnected_guest = make_app_with_wb(Workbook::new_blank(), "DiscGuest");
    disconnected_guest.wb.path = None;
    disconnected_guest.wb.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        off: [0; 4],
        part: "xl/media/missing_remote.png".into(),
        data: None,
        ext: "png".into(),
        name: "未同步图".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    disconnected_guest.doc.collab.room_lost = true;
    let disc_path = env.path("disconnected_must_not_write.xlsx");
    let disc_err = crate::doc_io::save::start_document_save_to(
        &mut disconnected_guest.wb,
        &mut disconnected_guest.tasks,
        None,
        true,
        &[],
        None,
        disconnected_guest.doc_gen,
        None,
        Some(sheetcore::xlsx::SaveTarget::new_file(&disc_path).unwrap()),
        None,
    )
    .expect_err("disconnected guest with unhydrated picture must fail closed");
    assert!(disc_err.contains("远端图片"));
    assert!(!disc_path.exists());

    // 5. Failover takeover guard: promoting an incomplete remote guest strips unhydrated pictures
    //    (keeping already-hydrated ones) and raises explicit collab_skipped_pictures NoticeBanner::Warn!
    let mut failover_guest = make_app_with_wb(Workbook::new_blank(), "FailoverGuest");
    failover_guest.wb.path = None;
    failover_guest.wb.sheets[0].pictures.push(make_picture(
        "xl/media/hydrated_ok.png",
        "已同步图",
        0,
        PNG_1X1.to_vec(),
    ));
    failover_guest.wb.sheets[0].pictures.push(Picture {
        rect: (4, 0, 6, 2),
        off: [0; 4],
        part: "xl/media/unhydrated_remote.png".into(),
        data: None,
        ext: "png".into(),
        name: "未下载完图".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    failover_guest.start_host();
    assert_eq!(
        failover_guest.wb.sheet(0).pictures.len(),
        1,
        "failover host takeover must strip unhydrated remote picture while keeping hydrated one"
    );
    assert_eq!(failover_guest.wb.sheet(0).pictures[0].name, "已同步图");
    assert!(
        failover_guest
            .doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("collab_skipped_pictures")),
        "failover strip guard must emit collab_skipped_pictures warning banner"
    );
    let failover_copy = env.path("failover_clean.xlsx");
    sheetcore::xlsx::save_atomic(&failover_copy, &failover_guest.wb)
        .expect("failover workbook after stripping unhydrated pictures must save cleanly");
    sheetcore::xlsx::verify_saved_package(&failover_copy).unwrap();

    failover_guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_host_security_whitelist_and_rate_limit_over_tcp() {
    let env = crate::test_env::TestEnv::new("collab-media-security-whitelist");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let legit_bytes = make_unique_png_payload(7000, 16 * 1024);
    let legit_digest = MediaDigest::of_bytes(&legit_bytes);

    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(make_picture(
        "xl/media/secret_room_pic.png",
        "合法图",
        0,
        legit_bytes.clone(),
    ));
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("whitelist_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostSec");
    host.start_host();
    host.poll_net();
    let port = host.net.as_ref().unwrap().port;
    let (_, pw) = host.active_share_addr_and_secret();
    let doc_name = host.wb.title();

    // Connect a raw current-gen peer in a background thread while polling host so overlay capture completes.
    let mut raw = {
        let doc_c = doc_name.clone();
        let pw_c = pw.clone();
        let jh = std::thread::spawn(move || {
            RawPeerConn::connect(
                port,
                99,
                "RawProber",
                &doc_c,
                &pw_c,
                sheetcore::sync::PROTOCOL_GEN_CURRENT,
                sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                true,
                true,
            )
            .expect("raw current-gen peer welcome")
        });
        while !jh.is_finished() {
            host.poll_net();
            std::thread::sleep(Duration::from_millis(5));
        }
        jh.join().unwrap()
    };

    // Drain initial snapshot until Snapshot / SnapshotChunk(last: true).
    loop {
        host.poll_net();
        let (_, _, msg) = raw.read_frame();
        if matches!(msg, Msg::Snapshot { .. } | Msg::SnapshotChunk { last: true, .. }) {
            break;
        }
    }

    // 1. Unauthorized digest request -> MediaError::Unauthorized with 0 MediaChunk bytes leaked!
    let bogus_sha = [0xDE; 32];
    raw.send_msg(&Msg::MediaGet {
        site: 99,
        req_id: 1,
        sha256: bogus_sha,
        offset: 0,
        max_bytes: 0,
        priority: 0,
    });
    let mut saw_unauth = false;
    for _ in 0..16 {
        host.poll_net();
        let (_, tag, msg) = raw.read_frame();
        match msg {
            Msg::MediaChunk { req_id: 1, .. } => {
                panic!("unauthorized digest must NEVER leak any MediaChunk bytes!");
            }
            Msg::MediaError {
                req_id: 1,
                sha256,
                code,
            } => {
                assert_eq!(tag, Some(COMPACT_TAG_MEDIA_ERROR));
                assert_eq!(sha256, bogus_sha);
                assert_eq!(code, MediaErrorCode::Unauthorized);
                saw_unauth = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_unauth, "host must reply MediaError::Unauthorized for unknown digest");

    // 2. Flood 71 unauthorized probes + 1 legitimate whitelisted request right after:
    //    host silently drops rate-limited excess probes (>64/10s) to prevent amplification,
    //    never leaks any chunk for unauthorized probes, and still serves the legitimate asset!
    for i in 2..=72u64 {
        let mut probe_sha = [0u8; 32];
        probe_sha[..8].copy_from_slice(&i.to_le_bytes());
        raw.send_msg(&Msg::MediaGet {
            site: 99,
            req_id: i,
            sha256: probe_sha,
            offset: 0,
            max_bytes: 0,
            priority: 2,
        });
    }
    raw.send_msg(&Msg::MediaGet {
        site: 99,
        req_id: 900,
        sha256: legit_digest.sha256,
        offset: 0,
        max_bytes: 0,
        priority: 0,
    });
    let mut unauth_count = 0usize;
    let mut received = Vec::new();
    let mut saw_compact_chunk_tag = false;
    loop {
        host.poll_net();
        let (_, tag, msg) = raw.read_frame();
        match msg {
            Msg::MediaChunk { req_id, .. } if (2..=72).contains(&req_id) => {
                panic!("unauthorized probe {req_id} leaked MediaChunk!");
            }
            Msg::MediaError {
                req_id,
                code: MediaErrorCode::Unauthorized,
                ..
            } if (2..=72).contains(&req_id) => {
                unauth_count += 1;
            }
            Msg::MediaChunk {
                req_id: 900,
                sha256,
                offset,
                total,
                raw_data,
                data_b64,
                done,
            } => {
                if tag == Some(COMPACT_TAG_MEDIA_CHUNK) {
                    saw_compact_chunk_tag = true;
                }
                assert_eq!(sha256, legit_digest.sha256);
                assert_eq!(offset as usize, received.len());
                assert_eq!(total, legit_digest.byte_len);
                if !raw_data.is_empty() {
                    received.extend_from_slice(&raw_data);
                } else if !data_b64.is_empty() {
                    received.extend_from_slice(&sheetcore::wire::b64_decode(&data_b64).unwrap());
                }
                if done {
                    break;
                }
            }
            Msg::MediaError { req_id: 900, code, .. } => {
                panic!("legitimate room asset must not fail: {code:?}");
            }
            _ => {}
        }
    }
    assert!(
        unauth_count < 71,
        "exceeding 64 invalid probes per 10s must rate-limit/drop excess probes (got {unauth_count} replies for 71 probes)"
    );
    assert!(saw_compact_chunk_tag, "media chunk must encode with compact tag 0x10");
    assert_eq!(received, legit_bytes);

    drop(raw);
    host.leave_session();
}

#[test]
fn collab_media_m9_lifecycle_cancel_stale_conn_gen_parked_backfill_and_zero_leaks() {
    let env = crate::test_env::TestEnv::new("collab-media-m9-lifecycle");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    let mut want_shas = Vec::new();
    for i in 0..10usize {
        let payload = make_unique_png_payload(8000 + i as u64, 96 * 1024);
        want_shas.push(MediaDigest::of_bytes(&payload).sha256);
        wb.sheets[0].pictures.push(make_picture(
            &format!("xl/media/m9_{i:02}.png"),
            &format!("生命周期图{i}"),
            (i as u32) * 3,
            payload,
        ));
    }
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("m9_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostM9");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("m9_host.xlsx", &addr.unwrap(), &secret);

    // 1. Stale conn_gen fencing + leave_session cancellation & cleanup.
    let mut guest = make_invite_guest(&invite, "GuestM9");
    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "guest joins M9 room",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    let active_gen = guest.doc.collab.media.conn_gen();
    assert!(active_gen > 0);
    // Inject a stale-generation MediaAssetReady with corrupted/bogus bytes; it MUST be ignored!
    let bogus_bytes = Arc::new(vec![0xFEu8; 64]);
    guest
        .net
        .as_ref()
        .unwrap()
        .inject_event_for_test(net::NetEvent::MediaAssetReady {
            conn_gen: active_gen.saturating_add(77),
            sha256: want_shas[0],
            bytes: Arc::clone(&bogus_bytes),
        });
    guest.poll_net();
    assert_ne!(
        guest.wb.sheet(0).pictures[0].data.as_deref(),
        Some(&*bogus_bytes),
        "stale conn_gen MediaAssetReady must never pollute current workbook"
    );

    guest.leave_session();
    assert!(!guest.doc.collab.media.has_pending());
    assert_eq!(guest.doc.collab.media.pending_count(), 0);
    assert!(!guest.doc.collab.media.is_active());

    // 2. Parked tab keeps GuestMediaState across tab switch & completes background backfill!
    let mut multi = make_invite_guest(&invite, "ParkedGuestM9");
    poll_until(
        &mut [&mut host, &mut multi],
        15,
        "multi-tab guest joins before parking tab 0",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    // Open a fresh local tab 1 so tab 0 (the remote collab guest) is parked in background!
    crate::doc_io::tabs::open_in_new_tab(&mut *multi, std::path::PathBuf::new());
    assert_eq!(multi.workspace.active_tab, 1);
    assert!(multi.workspace.tabs.len() >= 2);
    poll_until(
        &mut [&mut host, &mut multi],
        25,
        "parked collab tab 0 finishes background media backfill while user works in tab 1",
        |p| {
            let crate::doc_session::TabSlot::Parked(tab0) = &p[1].workspace.tabs[0] else {
                panic!("tab 0 must be parked");
            };
            !tab0.state.collab.media.has_pending()
                && tab0.core.wb.sheet(0).pictures.len() == 10
                && tab0
                    .core
                    .wb
                    .sheet(0)
                    .pictures
                    .iter()
                    .all(|pic| pic.data.is_some())
        },
    );
    // Switch back to tab 0 and verify all 10 pictures match exact SHA-256!
    crate::doc_io::tabs::switch_tab(&mut *multi, 0);
    for (i, pic) in multi.wb.sheet(0).pictures.iter().enumerate() {
        assert_eq!(
            MediaDigest::of_bytes(pic.data.as_ref().unwrap()).sha256,
            want_shas[i]
        );
    }
    multi.leave_session();

    // 3. Host teardown stops seeder pool cleanly with 0 leaked workers.
    host.net.as_ref().unwrap().shutdown();
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    while host.net.as_ref().unwrap().host_media_seeder_worker_count_for_test() > 0
        && Instant::now() < stop_deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        host.net.as_ref().unwrap().host_media_seeder_worker_count_for_test(),
        0,
        "host media seeder pool must exit all worker threads on shutdown"
    );
    host.leave_session();
    assert!(host.net.is_none());
}

#[test]
fn collab_media_gen9_gen8_interop_and_gen7_reject() {
    let env = crate::test_env::TestEnv::new("collab-media-gen9-gen8-interop");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // Part A: current-gen Host (`PROTOCOL_GEN_CURRENT`) with 1 small pic + 1 9 MiB pic
    // (> legacy 8 MiB inline cap, < binary media channel 64 MiB cap).
    let small_bytes = make_unique_png_payload(9001, 4096);
    let nine_mb_bytes = make_unique_png_payload(9002, 9 * 1024 * 1024);
    let nine_mb_digest = MediaDigest::of_bytes(&nine_mb_bytes);

    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(make_picture(
        "xl/media/small_interop.png",
        "小图",
        0,
        small_bytes.clone(),
    ));
    wb.sheets[0].pictures.push(make_picture(
        "xl/media/nine_mb_interop.png",
        "九兆图",
        5,
        nine_mb_bytes.clone(),
    ));
    wb.sheets[0].pictures_dirty = true;
    let host_path = env.path("interop_media_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostCurrent");
    host.start_host();
    host.poll_net();
    let port = host.net.as_ref().unwrap().port;
    let (addr, secret) = host.active_share_addr_and_secret();
    let pw = secret.clone();
    let doc_name = host.wb.title();
    let invite =
        session_lock::format_share_invite_message("interop_media_host.xlsx", &addr.unwrap(), &secret);

    // A1: Retired generations (including Gen 7, Gen 8, and `PROTOCOL_GEN_MIN_SUPPORTED - 1`)
    //     are denied at handshake before any legacy inline picture overlay is produced.
    let min_retired = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED - 1;
    for (site, retired) in [(70u32, 7u16), (80, 8), (85, min_retired)] {
        let doc_c = doc_name.clone();
        let pw_c = pw.clone();
        let jh = std::thread::spawn(move || {
            RawPeerConn::connect(port, site, "RetiredPeer", &doc_c, &pw_c, retired, retired, true, true)
        });
        while !jh.is_finished() {
            host.poll_net();
            std::thread::sleep(Duration::from_millis(5));
        }
        let err = jh.join().unwrap().err().expect("retired generation must be denied");
        match err {
            Msg::Denied { reason } => assert!(reason.contains("升级"), "{reason}"),
            other => panic!("expected Denied for Gen {retired}, got {other:?}"),
        }
    }

    // A3: Current-gen guest joins the SAME host room and receives BOTH pictures (including 9 MiB)
    //     over the binary media channel.
    let mut guest_cur = make_invite_guest(&invite, "GuestCurrent");
    poll_until(
        &mut [&mut host, &mut guest_cur],
        30,
        "current-gen guest receives both small + 9 MiB pictures via binary media channel",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.len() == 2
                && p[1].wb.sheet(0).pictures.iter().all(|pic| pic.data.is_some())
        },
    );
    assert!(
        guest_cur
            .doc
            .load
            .notice
            .as_ref()
            .is_none_or(|n| n.tag != Some("collab_skipped_pictures")),
        "current-gen guest must have 0 skipped pictures for 9 MiB image"
    );
    assert_eq!(
        MediaDigest::of_bytes(guest_cur.wb.sheet(0).pictures[1].data.as_ref().unwrap()),
        nine_mb_digest
    );
    guest_cur.leave_session();
    host.leave_session();

    // Part B: A retired Gen 8 host is refused before the password exchange. The guest sends no
    //         Hello and no Msg::MediaGet, and keeps no partial room state.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mock_port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut w = BufWriter::new(stream.try_clone().unwrap());
        let mut r = BufReader::new(stream);
        let ch = Msg::ChallengeSalt {
            nonce: 808,
            salt: sheetcore::wire::b64_encode(&[21u8; 16]),
            room_salt: sheetcore::wire::b64_encode(&[23u8; 16]),
            protocol_gen: 8,
            min_protocol_gen: 8,
            room_tag: String::new(),
        };
        writeln!(w, "{}", serde_json::to_string(&ch).unwrap()).unwrap();
        w.flush().unwrap();
        let mut line = String::new();
        // EOF (or a reset) means the guest hung up without answering the challenge.
        matches!(r.read_line(&mut line), Ok(0) | Err(_)) || line.trim().is_empty()
    });
    let mock_invite = session_lock::format_share_invite_message(
        "gen8-host.xlsx",
        &format!("127.0.0.1:{mock_port}"),
        "pw-g8",
    );
    let mut g10_to_g8 = make_invite_guest(&mock_invite, "Gen10ToGen8");
    poll_until(
        &mut [&mut g10_to_g8],
        10,
        "current guest refuses a retired Gen 8 host",
        |p| p[0].net.is_none(),
    );
    assert!(!g10_to_g8.doc.collab.joined_doc);
    assert!(g10_to_g8.wb.sheet(0).pictures.is_empty());
    assert_eq!(g10_to_g8.doc.collab.media.network_requests_sent, 0);
    assert!(srv.join().expect("mock Gen 8 server join"), "guest must not answer a retired host");
}

#[test]
fn collab_media_dispimg_cell_images_backfill_and_shared_drive_zero_transfer() {
    let env = crate::test_env::TestEnv::new("collab-media-dispimg-backfill");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let mut wb = Workbook::new_blank();
    let mut want_cell_img_digests = Vec::new();
    for i in 0..8usize {
        let id = format!("ID_DISPIMG_{i:02}");
        let payload = make_unique_png_payload(9500 + i as u64, 48 * 1024);
        want_cell_img_digests.push((id.clone(), MediaDigest::of_bytes(&payload)));
        wb.cell_images.insert(
            id.clone(),
            CellImage {
                data: Arc::new(payload),
                width: 1,
                height: 1,
                ext: "png".into(),
                alt: format!("单元格图{i}"),
            },
        );
        wb.sheets[0].set(
            i as u32,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(format!("_xlfn.DISPIMG(\"{id}\",1)").into()),
            },
        );
    }
    let float_payload = make_unique_png_payload(9600, 32 * 1024);
    let float_digest = MediaDigest::of_bytes(&float_payload);
    wb.sheets[0].pictures.push(make_picture(
        "xl/media/with_dispimg.png",
        "混合浮动图",
        10,
        float_payload,
    ));
    wb.sheets[0].pictures_dirty = true;

    let shared_path = env.path("dispimg_shared.xlsx");
    sheetcore::xlsx::save_atomic(&shared_path, &wb).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "HostDispImg");
    host.start_host();
    host.poll_net();
    let info = session_lock::read(&shared_path).expect("dispimg lock card");
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("dispimg_shared.xlsx", &addr.unwrap(), &secret);

    // 1. Blank invite guest pulls all 8 DISPIMG cell_images + 1 floating picture via binary media channel!
    let mut guest = make_invite_guest(&invite, "GuestDispImg");
    poll_until(
        &mut [&mut host, &mut guest],
        20,
        "invite guest hydrates all 8 DISPIMG cell_images and floating picture via media channel",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
                && p[1].wb.cell_images.len() == 8
                && p[1]
                    .wb
                    .sheet(0)
                    .pictures
                    .first()
                    .is_some_and(|pic| pic.data.is_some())
        },
    );
    assert_eq!(guest.doc.collab.media.network_requests_sent, 9);
    for (id, want) in &want_cell_img_digests {
        let img = guest
            .wb
            .cell_images
            .get(id)
            .unwrap_or_else(|| panic!("missing hydrated cell_image {id}"));
        assert_eq!(MediaDigest::of_bytes(&img.data), *want);
    }
    assert_eq!(
        MediaDigest::of_bytes(guest.wb.sheet(0).pictures[0].data.as_ref().unwrap()),
        float_digest
    );

    // Save-As round-trip preserves all 8 DISPIMG cell_images + floating picture cleanly!
    let guest_copy = env.path("guest_dispimg_copy.xlsx");
    sheetcore::xlsx::save_atomic(&guest_copy, &guest.wb).unwrap();
    sheetcore::xlsx::verify_saved_package(&guest_copy).unwrap();
    let reopened = sheetcore::xlsx::load(&guest_copy).unwrap();
    assert_eq!(reopened.cell_images.len(), 8);
    assert_eq!(reopened.sheet(0).pictures.len(), 1);
    for (id, want) in &want_cell_img_digests {
        assert_eq!(MediaDigest::of_bytes(&reopened.cell_images[id].data), *want);
    }

    // 2. Shared-drive peer opening the same saved file has 0 network pulls for all 8 DISPIMG + 1 floating pic!
    let mut peer = make_app_with_wb(sheetcore::xlsx::load(&shared_path).unwrap(), "PeerDispImg");
    peer.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut guest, &mut peer],
        15,
        "shared-drive peer with matching DISPIMG cell_images settles with 0 pulls",
        |p| {
            p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && !p[2].doc.collab.media.has_pending()
        },
    );
    assert_eq!(
        peer.doc.collab.media.network_requests_sent, 0,
        "shared-drive peer already holding all 8 DISPIMG + 1 floating picture must issue 0 media requests"
    );

    peer.leave_session();
    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_shared_drive_rev2_same_name_part_refreshes_stale_rev1_guest() {
    let env = crate::test_env::TestEnv::new("collab-media-rev1-vs-rev2-part");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    let rev1_pic0 = make_unique_png_payload(11001, 24 * 1024);
    let rev2_pic0 = make_unique_png_payload(11002, 28 * 1024);
    let unchanged_pic1 = make_unique_png_payload(11003, 24 * 1024);
    let rev2_digest = MediaDigest::of_bytes(&rev2_pic0);

    // Rev 1 file opened by stale shared-drive guest.
    let mut wb_rev1 = Workbook::new_blank();
    wb_rev1.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("Rev1".into()),
            formula: None,
        },
    );
    wb_rev1.sheets[0].pictures.push(make_picture(
        "xl/media/shared_logo.png",
        "徽标",
        0,
        rev1_pic0,
    ));
    wb_rev1.sheets[0].pictures.push(make_picture(
        "xl/media/shared_stamp.png",
        "印章",
        4,
        unchanged_pic1.clone(),
    ));
    wb_rev1.sheets[0].pictures_dirty = true;
    let rev1_dir = env.path("rev1");
    let rev2_dir = env.path("rev2");
    std::fs::create_dir_all(&rev1_dir).unwrap();
    std::fs::create_dir_all(&rev2_dir).unwrap();
    let rev1_path = rev1_dir.join("shared.xlsx");
    sheetcore::xlsx::save_atomic(&rev1_path, &wb_rev1).unwrap();

    // Rev 2 file saved by host (same workbook title `shared.xlsx`, SAME part names, modified bytes on pic 0!).
    let mut wb_rev2 = Workbook::new_blank();
    wb_rev2.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("Rev2".into()),
            formula: None,
        },
    );
    wb_rev2.sheets[0].pictures.push(make_picture(
        "xl/media/shared_logo.png",
        "徽标",
        0,
        rev2_pic0.clone(),
    ));
    wb_rev2.sheets[0].pictures.push(make_picture(
        "xl/media/shared_stamp.png",
        "印章",
        4,
        unchanged_pic1,
    ));
    wb_rev2.sheets[0].pictures_dirty = true;
    let rev2_path = rev2_dir.join("shared.xlsx");
    sheetcore::xlsx::save_atomic(&rev2_path, &wb_rev2).unwrap();

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&rev2_path).unwrap(), "HostRev2");
    host.start_host();
    host.poll_net();
    let info = session_lock::read(&rev2_path).expect("rev2 lock card");

    // Stale guest opens rev 1 (disk-backed!) and joins rev 2 host (non-delta snapshot since base_hash differs).
    let mut guest = make_app_with_wb(sheetcore::xlsx::load(&rev1_path).unwrap(), "GuestRev1");
    guest.join_lock(&info);
    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "stale rev1 disk-backed guest verifies local parts and refreshes modified pic0 from rev2 host",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
                && p[1].wb.sheet(0).pictures.len() == 2
                && p[1].wb.sheet(0).pictures[0].data.is_some()
        },
    );
    assert!(
        !guest.doc.collab.snapshot_is_delta,
        "different base_hash must take non-delta full snapshot path"
    );
    assert_eq!(
        guest.doc.collab.media.network_requests_sent, 1,
        "non-delta disk-backed guest must pull ONLY the 1 modified same-named part and skip the unchanged part via SHA check"
    );
    assert_eq!(
        MediaDigest::of_bytes(guest.wb.sheet(0).pictures[0].data.as_ref().unwrap()),
        rev2_digest,
        "guest must hydrate fresh rev2 bytes instead of silently keeping stale rev1 bytes"
    );
    assert!(
        guest.wb.sheet(0).pictures[1].data.is_none(),
        "unchanged disk-backed part verified by SHA must remain lazy (data == None)"
    );

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_media_dispimg_viewport_invalidation_notice_isolation_and_failed_save_guard() {
    let env = crate::test_env::TestEnv::new("collab-media-dispimg-vp-notice-save");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // Host has 1 DISPIMG cell_image AND 1 oversized (>64 MiB) floating picture that triggers
    // host-side `collab_skipped_pictures` warning banner.
    let disp_payload = make_unique_png_payload(12001, 20 * 1024);
    let disp_digest = MediaDigest::of_bytes(&disp_payload);
    let mut wb = Workbook::new_blank();
    wb.cell_images.insert(
        "ID_VP_CHECK".into(),
        CellImage {
            data: Arc::new(disp_payload),
            width: 1,
            height: 1,
            ext: "png".into(),
            alt: "视口刷新图".into(),
        },
    );
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("_xlfn.DISPIMG(\"ID_VP_CHECK\",1)".into()),
        },
    );
    wb.sheets[0].pictures.push(Picture {
        rect: (2, 0, 4, 2),
        off: [0; 4],
        part: "xl/media/over64m.png".into(),
        data: Some(Arc::new(vec![
            0u8;
            sheetcore::sync::MAX_MEDIA_ASSET_BYTES
                as usize
                + 1
        ])),
        ext: "png".into(),
        name: "超限大图".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });

    let mut host = make_app_with_wb(wb, "HostDispNotice");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("disp_notice.xlsx", &addr.unwrap(), &secret);

    let mut guest = make_invite_guest(&invite, "GuestDispNotice");
    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "guest joins room with DISPIMG + oversized skipped picture",
        |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot,
    );
    // Simulate a cached retained viewport captured BEFORE DISPIMG hydrated (to verify Fix #3).
    guest.caches.cf_inputs.grid.viewport.key = Some(crate::grid_render_cache::ViewportCacheKey {
        cell_epoch: crate::grid_render_cache::CellCacheEpoch {
            sheet_id: guest.wb.sheet(0).identity,
            doc_uid: guest.doc_uid,
            coord_epoch: 0,
            doc_gen: guest.doc_gen,
            cells: guest.wb.sheet(0).cell_version().clone(),
            style_rev: 0,
            styles_len: guest.wb.styles.len(),
            cf_gen: 0,
            cols_rev: 0,
            rows_rev: 0,
            hidden_cols_rev: 0,
            font_zoom_bits: 1.0f32.to_bits(),
            layout_zoom_bits: 1.0f32.to_bits(),
            paint_scale_bits: 1.0f32.to_bits(),
            show_formulas: false,
            protected: false,
            date_system: guest.wb.date_system,
            text_spill: true,
            fonts_gen: 0,
            font_atlas: crate::grid_render_cache::FontAtlasId::default(),
            tables_fp: 0,
            pivots_fp: 0,
            sparklines_len: 0,
            theme: 0,
            tabular_nums: false,
            filter_fp: None,
        },
        pixels_per_point_bits: 1.0f32.to_bits(),
        scroll_x_bits: 0,
        scroll_y_bits: 0,
        is_split: false,
        split_scroll_x_bits: 0,
        split_scroll_y_bits: 0,
        origin_x_bits: 0,
        origin_y_bits: 0,
        avail_x_bits: 800.0f32.to_bits(),
        avail_y_bits: 600.0f32.to_bits(),
        head_w_bits: 40.0f32.to_bits(),
        hh_bits: 24.0f32.to_bits(),
        fx: 0,
        fy: 0,
        page_mode: false,
        view_mode: 0,
        show_gridlines: true,
        ec_background: false,
        ec_color: [0; 3],
        error_marks_fp: (0, 0),
        locks_fp: (None, 0, 0),
        notes_len: 0,
        filter_fp: None,
        page_geo_fp: None,
    });
    // Force hydration path if already hydrated during fast poll.
    if guest.wb.cell_images.contains_key("ID_VP_CHECK") {
        guest.wb.cell_images.remove("ID_VP_CHECK");
        guest.doc.collab.media.reset_from_manifest(
            guest.net.as_ref().unwrap().connection_generation(),
            true,
            Vec::new(),
            vec![crate::collab_media::PendingCellImageMeta {
                id: "ID_VP_CHECK".into(),
                ext: "png".into(),
                alt: "视口刷新图".into(),
                width: 1,
                height: 1,
                sha256: disp_digest.sha256,
                byte_len: disp_digest.byte_len,
                needs_fetch: true,
            }],
            false,
        );
    }

    poll_until(
        &mut [&mut host, &mut guest],
        15,
        "DISPIMG hydrates, clears stale viewport key, and preserves collab_skipped_pictures banner",
        |p| !p[1].doc.collab.media.has_pending() && p[1].wb.cell_images.contains_key("ID_VP_CHECK"),
    );
    assert!(
        guest.caches.cf_inputs.grid.viewport.key.is_none(),
        "hydrating a DISPIMG cell_image must invalidate retained viewport cache key"
    );
    assert!(
        guest
            .doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("collab_skipped_pictures")),
        "completing media backfill must NOT clobber host-side collab_skipped_pictures (>64 MiB) banner"
    );

    // Verify Fix #5: a permanently failed DISPIMG cell_image blocks resume_deferred_media_save fail-closed!
    let bad_sha = [0xAB; 32];
    let cg = guest.net.as_ref().unwrap().connection_generation();
    guest.doc.collab.media.reset_from_manifest(
        cg,
        true,
        Vec::new(),
        vec![crate::collab_media::PendingCellImageMeta {
            id: "ID_MISSING_DISP".into(),
            ext: "png".into(),
            alt: "缺图".into(),
            width: 1,
            height: 1,
            sha256: bad_sha,
            byte_len: 100,
            needs_fetch: true,
        }],
        false,
    );
    assert!(guest.doc.collab.media.on_asset_failed(
        cg,
        bad_sha,
        false,
        "资源不存在".into(),
        Instant::now()
    ));
    assert_eq!(guest.doc.collab.media.failed_count(), 1);
    assert!(guest.wb.unhydrated_picture_parts().is_empty());
    let blocked_disp_path = env.path("must_not_save_failed_dispimg.xlsx");
    let target = sheetcore::xlsx::SaveTarget::new_file(&blocked_disp_path).unwrap();
    crate::doc_io::save::resume_deferred_media_save(&mut *guest, true, Some(target));
    assert!(
        guest.tasks.saving.is_none() && !blocked_disp_path.exists(),
        "failed DISPIMG cell_image (failed_count > 0) must fail closed on Save-As"
    );
    assert!(guest.status.contains("拉取失败") || guest.status.contains("远端图片"));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn m5p3d2_728_valid_png_collab_media_sync_grid_render_and_save_reopen_pixels() {
    use eframe::egui;

    let env = crate::test_env::TestEnv::new("m5p3d2-728-valid-png-e2e");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // Verify the shared 1x1 constant itself is a genuinely decodable PNG (not a corrupt CRC stub).
    let base_1x1 = image::load_from_memory(PNG_1X1)
        .expect("PNG_1X1 fixture must decode cleanly")
        .to_rgba8();
    assert_eq!(base_1x1.dimensions(), (1, 1));
    assert_eq!(base_1x1.get_pixel(0, 0).0, [255, 0, 0, 255]);

    // Build genuinely decodable floating PNG (24x16 red) + embedded DISPIMG PNG (16x16 green).
    let float_rgba = [210u8, 40, 30, 255];
    let cell_rgba = [30u8, 185, 70, 255];
    let float_png = make_valid_decodable_png(24, 16, float_rgba);
    let cell_png = make_valid_decodable_png(16, 16, cell_rgba);
    let float_digest = MediaDigest::of_bytes(&float_png);
    let cell_digest = MediaDigest::of_bytes(&cell_png);

    let mut wb = Workbook::new_blank();
    wb.cell_images.insert(
        "ID_VALID_GREEN".into(),
        CellImage {
            data: Arc::new(cell_png),
            width: 16,
            height: 16,
            ext: "png".into(),
            alt: "有效单元格图".into(),
        },
    );
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("_xlfn.DISPIMG(\"ID_VALID_GREEN\",1)".into()),
        },
    );
    wb.sheets[0].pictures.push(make_picture(
        "xl/media/valid_float.png",
        "有效浮动图",
        2,
        float_png,
    ));
    wb.sheets[0].pictures_dirty = true;

    let host_path = env.path("valid_png_host.xlsx");
    sheetcore::xlsx::save_atomic(&host_path, &wb).expect("save valid PNG host workbook");

    let mut host = make_app_with_wb(sheetcore::xlsx::load(&host_path).unwrap(), "HostValidPng");
    host.start_host();
    host.poll_net();
    let (addr, secret) = host.active_share_addr_and_secret();
    let invite =
        session_lock::format_share_invite_message("valid_png_host.xlsx", &addr.unwrap(), &secret);

    // 1. Invite guest syncs both valid PNGs over the real TCP binary media channel.
    let mut guest = make_invite_guest(&invite, "GuestValidPng");
    guest.app.prefs.name_onboarded = true;
    guest.app.autosave = false;
    guest.doc.collab.auto_share = false;
    guest.app.prefs.autorecover = false;
    guest.app.prefs.backup_enabled = false;
    guest.app.prefs.local_history = false;
    guest.print_studio.printers_requested = true;

    poll_until(
        &mut [&mut host, &mut guest],
        20,
        "guest hydrates both valid PNGs over binary media channel",
        |p| {
            p[1].doc.collab.joined_doc
                && !p[1].doc.collab.in_snapshot
                && !p[1].doc.collab.media.has_pending()
                && p[1].wb.cell_images.contains_key("ID_VALID_GREEN")
                && p[1]
                    .wb
                    .sheet(0)
                    .pictures
                    .first()
                    .is_some_and(|pic| pic.data.is_some())
        },
    );
    assert_eq!(guest.doc.collab.media.failed_count(), 0);

    // Decode hydrated bytes on guest directly and verify exact dimensions & RGBA pixels.
    let synced_float = guest.wb.sheet(0).pictures[0]
        .data
        .as_ref()
        .expect("hydrated floating PNG");
    assert_eq!(MediaDigest::of_bytes(synced_float), float_digest);
    let synced_float_img = image::load_from_memory(synced_float)
        .expect("hydrated floating PNG must decode")
        .to_rgba8();
    assert_eq!(synced_float_img.dimensions(), (24, 16));
    assert_eq!(synced_float_img.get_pixel(0, 0).0, float_rgba);

    let synced_cell = &guest.wb.cell_images["ID_VALID_GREEN"].data;
    assert_eq!(MediaDigest::of_bytes(synced_cell), cell_digest);
    let synced_cell_img = image::load_from_memory(synced_cell)
        .expect("hydrated DISPIMG PNG must decode")
        .to_rgba8();
    assert_eq!(synced_cell_img.dimensions(), (16, 16));
    assert_eq!(synced_cell_img.get_pixel(0, 0).0, cell_rgba);

    // 2. Drive real grid rendering frames on guest until BOTH decoded textures (exact 24x16 red
    //    floating PNG + exact 16x16 green DISPIMG PNG) upload via ImgCache AND paint onto the grid!
    fn collect_image_textures(shape: &egui::Shape, out: &mut Vec<egui::TextureId>) {
        match shape {
            egui::Shape::Mesh(m) if m.texture_id != egui::TextureId::default() => {
                if !out.contains(&m.texture_id) {
                    out.push(m.texture_id);
                }
            }
            egui::Shape::Vec(v) => {
                for s in v {
                    collect_image_textures(s, out);
                }
            }
            _ => {}
        }
    }

    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let mut sim_time = 0.0_f64;
    let render_deadline = Instant::now() + Duration::from_secs(10);
    let mut float_tex_id: Option<egui::TextureId> = None;
    let mut cell_tex_id: Option<egui::TextureId> = None;
    let mut float_drawn = false;
    let mut cell_drawn = false;
    while Instant::now() < render_deadline {
        sim_time += 0.04;
        let out = ctx.run(
            egui::RawInput {
                time: Some(sim_time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..Default::default()
            },
            |ctx| eframe::App::update(&mut *guest, ctx, &mut frame),
        );
        for (id, delta) in &out.textures_delta.set {
            if *id != egui::TextureId::default()
                && let egui::ImageData::Color(img) = &delta.image
                && let Some(first) = img.pixels.first()
            {
                let rgba = first.to_array();
                if img.size == [24, 16] && rgba == float_rgba {
                    float_tex_id = Some(*id);
                } else if img.size == [16, 16] && rgba == cell_rgba {
                    cell_tex_id = Some(*id);
                }
            }
        }
        let mut drawn_textures = Vec::new();
        for clipped in &out.shapes {
            collect_image_textures(&clipped.shape, &mut drawn_textures);
        }
        if let Some(tid) = float_tex_id
            && drawn_textures.contains(&tid)
        {
            float_drawn = true;
        }
        if let Some(tid) = cell_tex_id
            && drawn_textures.contains(&tid)
        {
            cell_drawn = true;
        }
        if float_drawn && cell_drawn {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !guest.caches.img_cache.has_failed_entries_for_test(),
        "valid PNG grid rendering must produce 0 ImgCache decode failures"
    );
    assert!(
        float_tex_id.is_some() && float_drawn,
        "real grid rendering must decode, upload, and draw the synced 24x16 floating PNG (tex={float_tex_id:?}, drawn={float_drawn})"
    );
    assert!(
        cell_tex_id.is_some() && cell_drawn,
        "real grid rendering must decode, upload, and draw the synced 16x16 DISPIMG PNG (tex={cell_tex_id:?}, drawn={cell_drawn})"
    );

    // 3. Save guest workbook to disk, verify OOXML package, reopen, and verify decoded pixels!
    let guest_saved = env.path("valid_png_guest_saved.xlsx");
    sheetcore::xlsx::save_atomic(&guest_saved, &guest.wb).expect("save guest valid PNG xlsx");
    sheetcore::xlsx::verify_saved_package(&guest_saved)
        .expect("saved valid PNG package must pass verify_saved_package");
    let reopened = sheetcore::xlsx::load(&guest_saved).expect("reopen saved valid PNG xlsx");
    assert_eq!(reopened.sheet(0).pictures.len(), 1);
    let reopened_float_raw = sheetcore::pic::read_part(
        &guest_saved,
        &reopened.sheet(0).pictures[0].part,
    )
    .expect("read reopened floating picture part");
    let reopened_float_img = image::load_from_memory(&reopened_float_raw)
        .expect("reopened floating PNG must decode")
        .to_rgba8();
    assert_eq!(reopened_float_img.dimensions(), (24, 16));
    assert_eq!(reopened_float_img.get_pixel(0, 0).0, float_rgba);

    let reopened_cell = reopened
        .cell_images
        .get("ID_VALID_GREEN")
        .expect("reopened DISPIMG cell image");
    let reopened_cell_img = image::load_from_memory(&reopened_cell.data)
        .expect("reopened DISPIMG PNG must decode")
        .to_rgba8();
    assert_eq!(reopened_cell_img.dimensions(), (16, 16));
    assert_eq!(reopened_cell_img.get_pixel(0, 0).0, cell_rgba);

    guest.leave_session();
    host.leave_session();
}

#[cfg(test)]
#[path = "m4x_11_media.rs"]
mod m4x_11;
