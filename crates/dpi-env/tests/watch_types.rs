// Watch types, mirroring `@earendil-works/pi-durable/env` + `packages/env/src/watch.ts`.

use dpi_env::durable::{FileChange, FileError, FileErrorCode, WatchMode, WatchTarget};
use dpi_env::watch::RemoteWatchOptions;

#[test]
fn file_change_tagged_union() {
    let paths = FileChange::Paths {
        paths: vec!["/a".to_string()],
    };
    let overflow = FileChange::Overflow;
    let failed = FileChange::Failed {
        error: FileError::simple(FileErrorCode::Invalid, "x"),
    };
    match &paths {
        FileChange::Paths { paths } => assert_eq!(paths, &vec!["/a".to_string()]),
        _ => panic!(),
    }
    assert_eq!(overflow, FileChange::Overflow);
    assert!(matches!(failed, FileChange::Failed { .. }));
}

#[test]
fn watch_mode_native_polling() {
    assert_eq!(WatchMode::Native.as_str(), "native");
    assert_eq!(WatchMode::Polling.as_str(), "polling");
}

#[test]
fn watch_target_defaults() {
    let t = WatchTarget::new("/x");
    assert!(!t.recursive);
    assert!(!t.exclude.hidden);
    assert!(t.exclude.names.is_empty());
}

#[test]
fn remote_watch_options_default() {
    let o = RemoteWatchOptions::default();
    assert!(o.mode.is_none());
    assert!(o.poll_interval_ms.is_none());
    assert!(o.max_directories.is_none());
    let o2 = RemoteWatchOptions {
        mode: Some(WatchMode::Polling),
        poll_interval_ms: Some(1000),
        max_directories: Some(5),
    };
    assert_eq!(o2.mode, Some(WatchMode::Polling));
}
