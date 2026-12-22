#[test]
fn invalid_audio_options_fail_before_device_lookup() {
    for (cmd, flag, values) in [
        ("measure", "--start-delay", &["NaN", "inf", "-1"][..]),
        ("record-noise", "--seconds", &["NaN", "inf", "-5", "0"]),
        ("measure", "--level-dbfs", &["NaN", "inf", "-inf"]),
        ("measure", "--ceiling-dbfs", &["NaN", "inf", "0"]),
    ] {
        for value in values {
            let mut cli = std::process::Command::new(env!("CARGO_BIN_EXE_flatfield-cli"));
            cli.args([cmd, "--input", "y"]);
            if cmd == "measure" {
                cli.args(["--output", "x"]);
            }
            let out = cli.args([flag, value]).output().unwrap();
            assert_eq!(out.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&out.stderr).starts_with(&format!("error: {flag}")));
        }
    }
}
