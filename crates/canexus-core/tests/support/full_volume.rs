//! Opt-in test helper for actual allocation exhaustion on a small dedicated
//! filesystem. Never use a production destination or the host filesystem.

use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const MAX_FILL: usize = 64 * 1024 * 1024;

pub(super) struct FullVolume {
    path: PathBuf,
}

impl FullVolume {
    pub(super) fn new() -> Self {
        let mount = fs::canonicalize(
            std::env::var_os("CANEXUS_TEST_FULL_VOLUME").expect("dedicated test mount"),
        )
        .unwrap();
        let parent = mount.parent().expect("never fill filesystem root");
        assert_ne!(
            fs::metadata(&mount).unwrap().dev(),
            fs::metadata(parent).unwrap().dev(),
            "a separate mounted filesystem is mandatory"
        );
        assert_eq!(
            fs::read_to_string(mount.join("canexus-full-volume-qualification")).unwrap(),
            "CANEXUS_TEST_FULL_VOLUME_V1\n",
            "explicit qualification marker is mandatory"
        );
        let path = mount.join(format!("canexus-test-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self { path }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Allocate actual blocks until a synchronized small write fails with
    /// ENOSPC. The hard bound protects against a misconfigured large mount.
    pub(super) fn fill(&self) {
        let mut file = File::create_new(self.path.join("filler")).unwrap();
        let large = vec![0x5a; 1024 * 1024];
        let small = [0x5a; 4096];
        let mut attempted = 0;
        for chunk in [large.as_slice(), small.as_slice()] {
            loop {
                attempted += chunk.len();
                assert!(attempted <= MAX_FILL, "test mount is too large");
                match file.write_all(chunk).and_then(|()| file.sync_data()) {
                    Ok(()) => {}
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
                        break;
                    }
                }
            }
        }
        println!("Observed real ENOSPC on isolated test filesystem");
    }

    pub(super) fn release(&self) {
        fs::remove_file(self.path.join("filler")).unwrap();
    }
}

impl Drop for FullVolume {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
