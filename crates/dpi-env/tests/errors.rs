// `toFileError` mapping, mirroring `packages/env/src/errors.ts`.

use dpi_env::connection::RemoteError;
use dpi_env::durable::FileErrorCode;
use dpi_env::errors::to_file_error;

fn remote(code: &str) -> RemoteError {
    RemoteError::from_fields(serde_json::json!({ "code": code, "message": "msg" }))
}

#[test]
fn maps_node_style_codes() {
    let cases = [
        ("aborted", FileErrorCode::Aborted),
        ("ENOENT", FileErrorCode::NotFound),
        ("EACCES", FileErrorCode::PermissionDenied),
        ("EPERM", FileErrorCode::PermissionDenied),
        ("ENOTDIR", FileErrorCode::NotDirectory),
        ("EISDIR", FileErrorCode::IsDirectory),
        ("EINVAL", FileErrorCode::Invalid),
        ("SYMLINK", FileErrorCode::Invalid),
        ("NOT_REGULAR", FileErrorCode::Invalid),
        ("unknown", FileErrorCode::Unknown),
        ("whatever", FileErrorCode::Unknown),
    ];
    for (code, expected) in cases {
        let fe = to_file_error(&remote(code), Some("/x"));
        assert_eq!(fe.code, expected, "code {code}");
        assert_eq!(fe.path.as_deref(), Some("/x"), "path for {code}");
        assert_eq!(fe.message, "msg");
    }
}

#[test]
fn remote_path_takes_precedence_over_fallback() {
    let e = RemoteError::from_fields(
        serde_json::json!({ "code": "ENOENT", "message": "m", "path": "/real" }),
    );
    let fe = to_file_error(&e, Some("/fallback"));
    assert_eq!(fe.path.as_deref(), Some("/real"));
    assert_eq!(fe.code, FileErrorCode::NotFound);
}

#[test]
fn aborted_result_checks_signal() {
    use chord::{AbortController, background_context, with_abort_signal};
    let controller = AbortController::new();
    let ctx = with_abort_signal(controller.signal(), &background_context());
    assert!(dpi_env::errors::abort_result_ctx::<()>(&ctx, Some("/p")).is_none());
    controller.abort(chord::AbortReason::Aborted);
    let r = dpi_env::errors::abort_result_ctx::<()>(&ctx, Some("/p"));
    assert!(r.is_some());
    let err = r.unwrap().err().unwrap();
    assert_eq!(err.code, FileErrorCode::Aborted);
    assert_eq!(err.message, "aborted");
    assert_eq!(err.path.as_deref(), Some("/p"));
}
