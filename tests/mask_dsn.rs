//! `scripts/mask-dsn`, which the helper scripts print DSNs through, never prints a password.

#[test]
fn helper_scripts_never_print_dsn_credentials() -> anyhow::Result<()> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/mask-dsn");
    for (dsn, secret, expected) in [
        (
            "mysql://u:review-before@review-after@127.0.0.1:41549/mysql",
            "review-",
            "mysql://***@127.0.0.1:41549/mysql",
        ),
        (
            "mysql://root:root@127.0.0.1/mysql",
            "root:root",
            "mysql://***@127.0.0.1/mysql",
        ),
        (
            "mysql:///mysql?socket=/s&user=e&password=a@b&x=1",
            "a@b",
            "mysql:///mysql?socket=/s&user=e&password=***&x=1",
        ),
        ("mysql://h:3306/db", "", "mysql://h:3306/db"),
    ] {
        let output = std::process::Command::new("bash")
            .arg(script)
            .arg(dsn)
            .output()?;
        assert!(output.status.success(), "mask-dsn failed for {dsn}");
        let printed = String::from_utf8(output.stdout)?;
        assert_eq!(printed.trim_end(), expected);
        if !secret.is_empty() {
            assert!(!printed.contains(secret), "{printed} leaks {secret}");
        }
    }
    Ok(())
}
