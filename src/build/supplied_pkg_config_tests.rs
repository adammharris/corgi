use super::{ensure_supplied_pkg_config, Store};
use std::ffi::OsString;
use std::fs;

#[test]
fn supplied_pkg_config_is_a_wrapper_corgi_answers_as_pkg_config() {
    let root =
        std::env::temp_dir().join(format!("corgi-supplied-pkg-config-{}", std::process::id()));
    let store = Store::new(root.clone()).unwrap();

    let executable = ensure_supplied_pkg_config(&store, "aarch64-unknown-linux-gnu").unwrap();
    let directory = executable.parent().unwrap();
    assert_eq!(
        executable.file_name().unwrap(),
        crate::pkg_config::EXECUTABLE
    );
    assert_eq!(
        fs::read_link(&executable).unwrap(),
        std::path::Path::new("driver")
    );
    assert!(directory.join("driver").is_file());
    assert_eq!(
        fs::read_to_string(directory.join("target")).unwrap(),
        "aarch64-unknown-linux-gnu"
    );
    // The driver dispatches on its name and the `target` file beside it.
    assert!(crate::pkg_config::is_invocation(&[OsString::from(
        &executable
    )]));
    // No sysroot: queries answer from PKG_CONFIG_PATH alone.
    assert!(!directory.join(crate::pkg_config::SYSROOT_FILE).exists());
    // Published once, then reused.
    assert_eq!(
        ensure_supplied_pkg_config(&store, "aarch64-unknown-linux-gnu").unwrap(),
        executable
    );

    fs::remove_dir_all(root).unwrap();
}
