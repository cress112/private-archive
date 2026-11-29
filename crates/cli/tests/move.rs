use std::process::Command;

#[test]
fn invalid_moves_are_rejected_before_store_access() {
    let home = tempfile::tempdir().unwrap();
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_private-archive"))
            .args(args)
            .env("HOME", home.path())
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .env("AWS_ENDPOINT_URL", "http://127.0.0.1:9")
            .output()
            .unwrap()
    };
    let help = command(&["mv", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--recursive-depth"));
    for (source, destination, recursive) in [
        ("local.txt", "s3://bucket/object", false),
        ("s3://bucket/object", "local.txt", false),
        ("s3://bucket/object", "b2://bucket/object", false),
        ("s3://bucket/", "s3://bucket/prefix/", true),
        ("s3://bucket/folder/", "s3://bucket/folder/sub", true),
        ("s3://bucket/object", "s3://bucket/object", false),
    ] {
        let mut args = vec!["mv", source, destination];
        if recursive {
            args.push("--recursive");
        }
        let output = command(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {:?}",
            output.stderr
        );
        assert!(output.stdout.is_empty());
    }
}
