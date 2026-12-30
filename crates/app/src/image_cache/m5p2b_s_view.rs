#![cfg(test)]
use super::*;

#[test]
fn m5p2b_s_1646_last_close_releases_queued_images_and_late_results() {
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    let env = crate::test_env::TestEnv::new("s-view-retire");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    let shared = Arc::new((Mutex::new(ImgJobQueue::default()), Condvar::new()));
    let (tx, rx) = mpsc::channel::<DecodeResult>();
    let cache = &mut a.caches.img_cache;
    // Park a worker before the first request without a thread or a sleep.
    cache.job_tx = Some(ImgJobSender {
        shared: shared.clone(),
    });
    cache.done_rx = Some(rx);
    let bytes = Arc::new(make_exif_jpeg_for_test(8, 8, 1));
    for n in 0..4 {
        let _ = a.mem_texture_state(&format!("unique{n}"), &bytes, 8, false, &ctx);
    }
    assert_eq!(a.caches.img_cache.in_flight.len(), 4);
    let running = {
        let mut q = shared.0.lock().unwrap();
        assert_eq!(q.queue.len(), 4);
        let ImgDecodeJob::MemBytes { key, .. } = q.start_next().unwrap() else {
            panic!()
        };
        key
    };
    let delivered = {
        let mut q = shared.0.lock().unwrap();
        let request = q.start_next().unwrap();
        let ticket = request.ticket().clone();
        assert!(q.running.remove(&ticket));
        ticket
    };
    tx.send((delivered, ImgCache::decode_color_image(&bytes, 8)))
        .unwrap();
    a.force_close_tab(0);
    assert!(!a.workspace.has_open_workbook);
    let cache = &mut a.caches.img_cache;
    assert!(cache.in_flight.is_empty());
    assert!(shared.0.lock().unwrap().running.is_empty());
    assert_eq!(cache.done_rx.as_ref().unwrap().try_iter().count(), 0);
    // Closing the worker altogether is also fine.
    let _ = tx.send((running, ImgCache::decode_color_image(&bytes, 8)));
    cache.poll(&ctx);
    assert_eq!(
        cache.done_rx.as_ref().map_or(0, |rx| rx.try_iter().count()),
        0
    );
    assert!(cache.entries.is_empty() && cache.bytes_used == 0);
    assert_eq!(
        shared.0.lock().unwrap().queue.len(),
        0,
        "closed document left pending decodes"
    );
    assert_eq!(Arc::strong_count(&bytes), 1);
    eprintln!(
        "remaining jobs=0, pending results=0, shared byte owners={}",
        Arc::strong_count(&bytes)
    );
}

#[test]
fn m5p2b_s_1646_a_second_owner_keeps_the_shared_decode() {
    use std::sync::{Arc, Condvar, Mutex};
    let _env = crate::test_env::TestEnv::new("s-view-shared");
    let ctx = egui::Context::default();
    let shared = Arc::new((Mutex::new(ImgJobQueue::default()), Condvar::new()));
    let mut c = ImgCache::default();
    c.job_tx = Some(ImgJobSender {
        shared: shared.clone(),
    });
    let bytes = Arc::new(make_exif_jpeg_for_test(8, 8, 1));
    c.tag_doc("shared", 1);
    c.tag_doc("shared", 2);
    let key = c.begin_decode("shared").unwrap();
    c.job_tx.as_ref().unwrap().send(ImgDecodeJob::MemBytes {
        key: key.clone(),
        bytes,
        max_dim: 8,
        wake: ctx,
    });
    c.forget_document(1);
    assert_eq!(shared.0.lock().unwrap().queue.len(), 1);
    assert_eq!(c.in_flight.get("shared"), Some(&key.1));
    c.forget_document(2);
    assert_eq!(shared.0.lock().unwrap().queue.len(), 0);
}

#[test]
fn m5p2b_s_1646_retire_superseded_requests_before_texture_eviction() {
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    let env = crate::test_env::TestEnv::new("s-view-sync-retire");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    let shared = Arc::new((Mutex::new(ImgJobQueue::default()), Condvar::new()));
    let (_tx, rx) = mpsc::channel::<DecodeResult>();
    let cache = &mut a.caches.img_cache;
    cache.job_tx = Some(ImgJobSender {
        shared: shared.clone(),
    });
    cache.done_rx = Some(rx);
    let bytes = Arc::new(make_exif_jpeg_for_test(8, 8, 1));
    let replacement = Arc::new(make_exif_jpeg_for_test(6, 6, 1));
    for name in ["running", "queued", "replaced"] {
        assert!(matches!(
            a.mem_texture_state(name, &bytes, 8, false, &ctx),
            ImgTexState::Loading
        ));
    }
    let running = shared
        .0
        .lock()
        .unwrap()
        .start_next()
        .unwrap()
        .ticket()
        .clone();
    for name in ["running", "queued"] {
        assert!(matches!(
            a.mem_texture_state(name, &bytes, 8, true, &ctx),
            ImgTexState::Ready(_)
        ));
    }
    assert!(matches!(
        a.mem_texture_state("replaced", &replacement, 8, false, &ctx),
        ImgTexState::Loading
    ));
    for n in 0..IMG_CACHE_MAX {
        let key = format!("other/{n}");
        a.caches.img_cache.tag_doc(&key, a.doc_uid);
        a.caches.img_cache.insert_lru(key, None);
    }
    assert!(!a.caches.img_cache.entry_docs.contains_key(&running.0));
    let owners = Arc::strong_count(&bytes);
    a.force_close_tab(0);
    let q = shared.0.lock().unwrap();
    eprintln!(
        "running after eviction={}, queued={}, original owners={owners}",
        q.running.len(),
        q.queue.len()
    );
    assert!(q.running.is_empty() && q.queue.is_empty());
    assert_eq!(owners, 1);
    assert_eq!(Arc::strong_count(&replacement), 1);
    assert!(a.caches.img_cache.in_flight.is_empty());
}
