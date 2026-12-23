//! `cua cloud add aws` feature wiring and offline prerequisite behavior.
//!
//! Regression coverage for trycua/cua#7911: builds with the `aws` feature
//! (which `CD: cua SDK` enables via `cua-cli/aws`) must execute `add_aws`
//! instead of returning the missing-feature `unsupported` refusal, while
//! builds without `aws` must keep reporting that refusal.

mod common;

use common::Home;

fn isolated_aws_home() -> Home {
    let mut h = Home::new();
    let config = h.dir.path().join("aws-config").display().to_string();
    let creds = h.dir.path().join("aws-credentials").display().to_string();
    h.set("AWS_EC2_METADATA_DISABLED", "true")
        .set("AWS_CONFIG_FILE", config)
        .set("AWS_SHARED_CREDENTIALS_FILE", creds);
    h
}

#[tokio::test]
async fn cloud_add_aws_help_succeeds() {
    let h = isolated_aws_home();
    let o = h.run(&["cloud", "add", "aws", "--help"]).await;
    o.ok();
    assert!(o.stdout.contains("--list"), "{o:?}");
    assert!(o.stdout.contains("--down"), "{o:?}");
}

#[cfg(feature = "aws")]
#[tokio::test]
async fn cloud_add_aws_reaches_handler_when_aws_feature_enabled() {
    let h = isolated_aws_home();

    let o = h.run(&["cloud", "add", "aws"]).await;
    assert_eq!(o.code, 6, "expected cloud error, not unsupported: {o:?}");
    assert!(
        !o.stderr.contains("doesn't include AWS support"),
        "aws feature is enabled: {o:?}"
    );
    assert!(o.stderr.contains("aws is not connected here"), "{o:?}");
    assert!(o.stderr.contains("cua cloud connect aws"), "{o:?}");

    let list = h.run(&["cloud", "add", "aws", "--list"]).await;
    list.ok();
    assert!(list.stdout.contains("No AWS hosts here."), "{list:?}");

    let bad_count = h.run(&["cloud", "add", "aws", "--count", "0"]).await;
    assert_eq!(bad_count.code, 2, "{bad_count:?}");
    assert!(
        bad_count.stderr.contains("--count is 1 to 20"),
        "{bad_count:?}"
    );

    // `aws` implies `byoc`, so `cua cloud trust aws` must stay available too.
    let trust = h.run(&["cloud", "trust", "aws"]).await;
    trust.ok();
    assert!(!trust.stdout.trim().is_empty(), "{trust:?}");
}

#[cfg(not(feature = "aws"))]
#[tokio::test]
async fn cloud_add_aws_reports_unsupported_without_aws_feature() {
    let h = isolated_aws_home();
    let o = h.run(&["cloud", "add", "aws"]).await;
    assert_eq!(o.code, 4, "{o:?}");
    assert!(
        o.stderr.contains("this build doesn't include AWS support"),
        "{o:?}"
    );
}
