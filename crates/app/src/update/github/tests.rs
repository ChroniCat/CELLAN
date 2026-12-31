#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use crate::update::{self, cng::TestKeyPair, make_test_signed_release};
use std::cell::Cell;
use std::rc::Rc;

const NOTES: &str = "[CELLAN:windows-x86_64-v3] Update";
const RAW: &[u8] = b"MZ-demo";
const INDEX: &str =
    "/ChroniCat/CELLAN/releases/latest/download/CELLAN-windows-x86_64-v3.manifest.txt";
const TAGGED: &str = "https://github.com/ChroniCat/CELLAN/releases/download/v99.1/CELLAN-windows-x86_64-v3.manifest.txt";
const PACKAGE: &str = "/ChroniCat/CELLAN/releases/download/v99.1/CELLAN-windows-x86_64-v3.exe";
const CDN: &str = "https://release-assets.githubusercontent.com/github-production-release-asset/1455076445/abe2-f7c4?opaque=%2F";

struct Offline {
    bytes: Vec<u8>,
    read: Rc<Cell<usize>>,
    chunk: usize,
}

impl Body for Offline {
    fn read(&mut self, max: usize, _: &Budget) -> Result<&[u8], String> {
        let start = self.read.get();
        let end = (start + max.min(self.chunk)).min(self.bytes.len());
        self.read.set(end);
        Ok(&self.bytes[start..end])
    }
}

fn reply(bytes: &[u8]) -> Response<Offline> {
    Response {
        status: 200,
        location: None,
        length: Some(bytes.len() as u64),
        range: None,
        body: Offline {
            bytes: bytes.to_vec(),
            read: Rc::new(Cell::new(0)),
            chunk: 1,
        },
    }
}

fn moved(url: &str) -> Response<Offline> {
    Response {
        status: 302,
        location: Some(url.into()),
        ..reply(&[])
    }
}

fn signed(env: &TestEnv) -> (SignedManifest, Vec<u8>) {
    let kp = TestKeyPair::generate();
    env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
    make_test_signed_release(&kp, "99.1", RAW, NOTES)
}

fn probe_replies(replies: Vec<Response<Offline>>) -> Option<AvailableUpdate> {
    let mut replies = replies.into_iter();
    probe_with(&mut |_, _, _| replies.next().ok_or_else(|| "offline".into()))
}

#[test]
fn github_stable_target_is_pinned_and_only_two_pe_bytes_are_probed() {
    let env = TestEnv::new("github-target");
    let (manifest, full) = signed(&env);
    let exe = reply(&full); // A CDN ignoring Range must not trigger a full download.
    let read = exe.body.read.clone();
    let mut replies = [
        moved(TAGGED),
        moved(CDN),
        reply(manifest.to_manifest_text().as_bytes()),
        moved(CDN),
        exe,
    ]
    .into_iter();
    let mut hits = Vec::new();
    let found = probe_with(&mut |target, peek, _| {
        hits.push((target.host, target.path.clone(), peek));
        Ok(replies.next().expect("no retries or unplanned requests"))
    })
    .unwrap();
    let resource = CDN
        .strip_prefix("https://release-assets.githubusercontent.com")
        .unwrap();
    assert_eq!(
        hits,
        vec![
            (GITHUB, INDEX.to_owned(), false),
            (
                GITHUB,
                TAGGED
                    .strip_prefix("https://github.com")
                    .unwrap()
                    .to_owned(),
                false
            ),
            (ASSETS, resource.to_owned(), false),
            (GITHUB, PACKAGE.to_owned(), true),
            (ASSETS, resource.to_owned(), true),
        ]
    );
    assert_eq!(read.get(), 2);
    assert_eq!(
        found,
        AvailableUpdate {
            manifest,
            source: UpdateSource::GitHub
        }
    );
}

#[test]
fn github_redirects_reject_other_origins_repos_targets_and_loops() {
    let _env = TestEnv::new("github-redirect");
    for bad in [
        TAGGED.replace("https:", "http:"),
        TAGGED.replace("github.com", "github.com.invalid"),
        TAGGED.replace("github.com", "user@github.com"),
        TAGGED.replace("github.com", "github.com:8080"),
        TAGGED.replace("ChroniCat", "elsewhere"),
        TAGGED.replace("windows-x86_64-v3", "win7-x86_64"),
        TAGGED.replace("windows-x86_64-v3", "linux-x86_64-v3"),
        TAGGED.replace("99.1", "99.1-rc"),
        TAGGED.replace("99.1", "99.1/../v99.2"),
        TAGGED.replace("/v99.1/", "/v99.1%2F"),
        format!("{TAGGED}#other"),
        format!("{TAGGED}\r\ninvalid"),
        CDN.to_owned(),
    ] {
        let mut calls = 0;
        assert!(
            probe_with(&mut |_, _, _| {
                calls += 1;
                Ok(moved(&bad))
            })
            .is_none()
        );
        assert_eq!(calls, 1);
    }
    for bad in [
        CDN.replace("1455076445", "1"),
        CDN.replace("https://", "//"),
        CDN.replace("https:", "http:"),
        CDN.replace("release-assets.", "release-assets.example."),
        CDN.replace("abe2", "%2e%2e/abe2"),
        TAGGED.to_owned(),
    ] {
        let mut replies = [moved(TAGGED), moved(&bad)].into_iter();
        assert!(probe_with(&mut |_, _, _| Ok(replies.next().unwrap())).is_none());
    }
    let mut replies = [moved(TAGGED), moved(CDN), moved(CDN)].into_iter();
    assert!(probe_with(&mut |_, _, _| Ok(replies.next().unwrap())).is_none());
}

#[test]
fn github_probe_skips_missing_wrong_or_untrusted_releases() {
    let env = TestEnv::new("github-manifest");
    let kp = TestKeyPair::generate();
    env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
    let make = |v: &str, notes: &str| {
        make_test_signed_release(&kp, v, RAW, notes)
            .0
            .to_manifest_text()
    };
    let ok = make("99.1", NOTES);
    let mut unknown_size = reply(&vec![b'a'; update::MAX_MANIFEST_BYTES + 2]);
    unknown_size.length = None;
    unknown_size.body.chunk = usize::MAX;
    let read = unknown_size.body.read.clone();
    for first in [
        unknown_size,
        Response {
            status: 404,
            ..reply(ok.as_bytes())
        },
        Response {
            length: Some(u64::MAX),
            ..reply(ok.as_bytes())
        },
        Response {
            length: Some(5),
            ..reply(ok.as_bytes())
        },
        reply(make(update::VERSION, NOTES).as_bytes()),
        reply(make("1.0", NOTES).as_bytes()),
        reply(make("99.1.2.3", NOTES).as_bytes()),
        reply(make("99.1", "[CELLAN:windows-7] Other").as_bytes()),
        reply(make("99.1", "[CELLAN:linux-x86_64-v3] Other").as_bytes()),
        reply(make("99.1", "Legacy").as_bytes()),
        reply(ok.replace("Update", "Changed").as_bytes()),
        reply(ok.replace("CELLAN.exe", "other.exe").as_bytes()),
        reply(format!("{ok}version=99.1\n").as_bytes()),
    ] {
        let mut once = Some(first);
        assert!(
            probe_with(&mut |_, _, _| Ok(once
                .take()
                .expect("invalid manifest must never fetch PE")))
            .is_none()
        );
    }
    assert_eq!(read.get(), update::MAX_MANIFEST_BYTES + 1);
    assert!(probe_replies(vec![]).is_none());
    assert!(
        probe_replies(vec![
            moved(&TAGGED.replace("99.1", "99.2")),
            reply(ok.as_bytes()),
            reply(RAW)
        ])
        .is_none()
    );
}

#[test]
fn github_probe_checks_executable_range_size_and_magic() {
    let env = TestEnv::new("github-range");
    let (manifest, full) = signed(&env);
    let index = || reply(manifest.to_manifest_text().as_bytes());
    let partial = |n: usize| Response {
        status: 206,
        range: Some(format!("bytes 0-1/{n}")),
        ..reply(b"MZ")
    };
    for n in [RAW.len(), full.len()] {
        assert!(probe_replies(vec![index(), partial(n)]).is_some());
    }
    for second in [
        Response {
            status: 404,
            ..reply(RAW)
        },
        Response {
            status: 206,
            ..reply(b"MZ")
        },
        Response {
            range: Some("bytes 1-2/7".into()),
            ..partial(7)
        },
        Response {
            length: Some(3),
            ..partial(7)
        },
        Response {
            length: None,
            ..reply(b"M")
        },
        Response {
            length: None,
            ..reply(b"<html>")
        },
        reply(b"MZ"),
        partial(8),
    ] {
        assert!(probe_replies(vec![index(), second]).is_none());
    }
    assert!(probe_replies(vec![index()]).is_none());
}

#[test]
fn github_download_is_bounded_cancellable_and_uses_signed_version() {
    let env = TestEnv::new("github-download");
    let (manifest, full) = signed(&env);
    let budget = Budget {
        end: Instant::now() + Duration::from_secs(15),
        cancel: None,
    };
    for (index, bytes) in [RAW, full.as_slice()].into_iter().enumerate() {
        let dest = env.path(&format!("{index}.part"));
        let mut progress = Vec::new();
        let hash = download_with(
            &manifest,
            &dest,
            &budget,
            &mut |n, total| progress.push((n, total)),
            &mut |target, peek, _| {
                assert_eq!(target.host, GITHUB);
                assert_eq!(target.path, PACKAGE);
                assert!(!peek);
                Ok(reply(bytes))
            },
        )
        .unwrap();
        assert_eq!(hash.as_ref(), Some(&manifest.sha256));
        assert_eq!(
            progress.last(),
            Some(&(bytes.len() as u64, bytes.len() as u64))
        );
        update::verify_and_finalize_staged_exe_with_sha(&dest, &manifest, hash.as_deref()).unwrap();
        assert_eq!(std::fs::read(dest).unwrap(), full);
    }
    let blocked = env.path("blocked.part");
    let mut never = |_: &Endpoint, _: bool, _: &Budget| -> Result<Response<Offline>, String> {
        panic!("unexpected network access")
    };
    let expired = Budget {
        end: Instant::now(),
        cancel: None,
    };
    // Exercise real WinHTTP handle creation, request options and cancellation.
    // The expired budget stops both GET variants before WinHttpSendRequest.
    #[cfg(all(windows, target_arch = "x86_64"))]
    for peek in [false, true] {
        let local = Endpoint {
            host: "127.0.0.1",
            path: "/never-sent".into(),
        };
        let err = transport::open(&local, peek, &expired).err();
        assert_eq!(err.as_deref(), Some(TIMEOUT));
    }
    let cancelled = Budget {
        cancel: Some(
            update::HTTP_DOWNLOAD_CANCEL_GEN
                .load(std::sync::atomic::Ordering::Acquire)
                .wrapping_sub(1),
        ),
        ..budget
    };
    for (b, expected) in [(&expired, TIMEOUT), (&cancelled, CANCELLED)] {
        assert_eq!(
            download_with(&manifest, &blocked, b, &mut |_, _| {}, &mut never).unwrap_err(),
            expected
        );
    }
    let mut wrong = manifest.clone();
    wrong.notes.push('!');
    assert!(download_with(&wrong, &blocked, &budget, &mut |_, _| {}, &mut never).is_err());
    assert!(!blocked.exists());
    let too_long = vec![b'x'; full.len() + 7];
    for (i, response) in [
        Response {
            status: 206,
            ..reply(RAW)
        },
        Response {
            length: Some(u64::MAX),
            ..reply(RAW)
        },
        Response {
            length: None,
            ..reply(&too_long)
        },
        Response {
            length: None,
            ..reply(b"MZ")
        },
        Response {
            length: Some(full.len() as u64),
            ..reply(RAW)
        },
    ]
    .into_iter()
    .enumerate()
    {
        let part = env.path(&format!("bad{i}.part"));
        let mut once = Some(response);
        assert!(
            download_with(
                &manifest,
                &part,
                &budget,
                &mut |_, _| {},
                &mut |_, _, _| Ok(once.take().unwrap())
            )
            .is_err()
        );
        if part.exists() {
            assert!(std::fs::metadata(&part).unwrap().len() <= full.len() as u64);
        }
    }
}
