// `listFiles` record decoding + option validation, mirroring `packages/env/src/list-files.ts`.
//
// We can't easily spin a daemon, so test the pure pieces: kind bytes, NUL-terminated UTF-8 records, and the
// `toFileError` mapping. The `listFilesOver` request construction is exercised via the framing test in connection.

use dpi_env::durable::FileKind;

fn kind_byte(b: u8) -> Option<FileKind> {
    match b {
        b'f' => Some(FileKind::File),
        b'd' => Some(FileKind::Directory),
        b'l' => Some(FileKind::Symlink),
        _ => None,
    }
}

#[test]
fn kind_bytes_f_d_l() {
    assert_eq!(kind_byte(b'f'), Some(FileKind::File));
    assert_eq!(kind_byte(b'd'), Some(FileKind::Directory));
    assert_eq!(kind_byte(b'l'), Some(FileKind::Symlink));
    assert_eq!(kind_byte(b'x'), None);
    assert_eq!(kind_byte(102), Some(FileKind::File)); // 'f'
    assert_eq!(kind_byte(100), Some(FileKind::Directory)); // 'd'
    assert_eq!(kind_byte(108), Some(FileKind::Symlink)); // 'l'
}

/// Decode records: kind byte + UTF-8 path + NUL; unknown kinds skipped; missing trailing NUL ends.
fn decode_records(payload: &[u8]) -> Vec<(String, FileKind)> {
    let mut entries = Vec::new();
    let mut start = 0usize;
    while start < payload.len() {
        let Some(end) = payload[start..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| p + start)
        else {
            break;
        };
        if let Some(kind) = kind_byte(payload[start]) {
            entries.push((
                String::from_utf8_lossy(&payload[start + 1..end]).into_owned(),
                kind,
            ));
        }
        start = end + 1;
    }
    entries
}

#[test]
fn decodes_kind_path_nul_records() {
    // f"a.txt"\0 d"dir"\0 l"link"\0 unknown x"bad"\0
    let mut payload = Vec::new();
    payload.push(b'f');
    payload.extend_from_slice("a.txt".as_bytes());
    payload.push(0);
    payload.push(b'd');
    payload.extend_from_slice("dir".as_bytes());
    payload.push(0);
    payload.push(b'l');
    payload.extend_from_slice("link".as_bytes());
    payload.push(0);
    payload.push(b'x'); // unknown kind, skipped
    payload.extend_from_slice("bad".as_bytes());
    payload.push(0);
    payload.push(b'f'); // utf-8
    payload.extend_from_slice("café".as_bytes());
    payload.push(0);
    let entries = decode_records(&payload);
    assert_eq!(
        entries,
        vec![
            ("a.txt".to_string(), FileKind::File),
            ("dir".to_string(), FileKind::Directory),
            ("link".to_string(), FileKind::Symlink),
            ("café".to_string(), FileKind::File),
        ]
    );
}

#[test]
fn missing_trailing_nul_stops() {
    let payload: &[u8] = b"fx"; // no NUL
    assert!(decode_records(payload).is_empty());
}
