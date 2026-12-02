// `LocalNodeExecutionEnv` re-creation (pi-durable excluded): real fs + exec on a temp dir.

use chord::background_context;
use dpi_env::durable::{ExecutionEnv, FileContent, ShellCommand, ok};
use dpi_env::local::LocalNodeExecutionEnv;

#[tokio::test]
async fn fs_roundtrip_and_exec() {
    let ctx = background_context();
    let dir = std::env::temp_dir().join(format!("dpi-env-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let env = LocalNodeExecutionEnv::new(dir.to_string_lossy().into_owned(), None, None);
    assert_eq!(env.id(), "node:local");

    let file = "hello.txt";
    env.write_file(file, FileContent::Text("hi\nthere\n".into()), &ctx)
        .await
        .unwrap();
    let read = env.read_text_file(file, &ctx).await.unwrap();
    assert_eq!(read, "hi\nthere\n");

    let lines = env
        .read_text_lines(file, Default::default(), &ctx)
        .await
        .unwrap();
    assert_eq!(lines, vec!["hi".to_string(), "there".to_string()]);

    let info = env.file_info(file, &ctx).await.unwrap();
    assert_eq!(info.kind, dpi_env::durable::FileKind::File);

    // exec shell
    let res = env
        .exec(ShellCommand::Shell("printf hi".into()), None, &ctx)
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);

    // error mapping: reading a missing file → not_found
    let err = env.read_text_file("nope.txt", &ctx).await.err().unwrap();
    assert_eq!(err.code, dpi_env::durable::FileErrorCode::NotFound);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn ok_err_helpers() {
    let r: dpi_env::durable::Result<i32, ()> = ok(1);
    assert!(r.is_ok());
}
