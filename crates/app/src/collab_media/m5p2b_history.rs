#![cfg(test)]
use super::*;

#[test]
fn m5p2b_717_disk_sweep_survives_short_sessions_and_independent_roots() {
    let env = crate::test_env::TestEnv::new("media-cache-shared-root");
    for fresh in [true, false] {
        let root = env.path(if fresh { "short" } else { "long" });
        let make = || MediaDiskCache::with_root(root.clone(), 256, 20);
        let stable = (!fresh).then(|| make());
        let stats = || {
            let sizes: Vec<_> = std::fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| e.path().extension().is_some_and(|s| s == "bin"))
                .map(|e| e.metadata().unwrap().len())
                .collect();
            (sizes.len(), sizes.iter().sum::<u64>())
        };
        // Start with stale content from a previous process, under the same root.
        std::fs::create_dir_all(&root).unwrap();
        for i in 200..208u8 {
            let data = vec![i; 60];
            let digest = sha256_digest(&data);
            std::fs::write(make().entry_path(&digest), data).unwrap();
        }
        for i in 1..=48u8 {
            let data = vec![i; 60];
            let digest = sha256_digest(&data);
            let current = stable.clone().unwrap_or_else(&make);
            current.put(&digest, &data).unwrap();
            if i == 1 {
                let before = stats();
                current.put(&digest, &data).unwrap();
                assert_eq!(stats(), before);
                assert_eq!(*current.get_verified(&digest, Some(60)).unwrap(), data);
            }
            if i % 16 == 0 {
                let (n, bytes) = stats();
                eprintln!("fresh={fresh} writes={i} count={n} bytes={bytes}");
                assert!(
                    n > 0 && n <= 4 && bytes <= 256,
                    "fresh={fresh} writes={i} count={n} bytes={bytes}"
                );
            }
        }
        std::thread::scope(|scope| {
            for i in 0..4u8 {
                let cache = make();
                scope.spawn(move || {
                    for j in 0..4u8 {
                        let data = vec![100 + i * 4 + j; 60];
                        cache.put(&sha256_digest(&data), &data).unwrap();
                    }
                });
            }
        });
        let (n, bytes) = stats();
        assert!(
            n > 0 && n <= 4 && bytes <= 256,
            "concurrent writes left {n} entries {bytes} bytes"
        );
    }
}
