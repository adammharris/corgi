//! A target's toolchain, as a script of the project's reports it.
//!
//! Some targets link against things no one may redistribute and no one wants
//! to pin by hash: Apple's SDK is gigabytes, made from an Xcode download,
//! and sits somewhere different on each machine. So `corgi.toml` names a
//! script instead:
//!
//! ```toml
//! [targets."aarch64-apple-ios"]
//! probe = "scripts/apple-toolchain.sh"
//! ```
//!
//! It runs outside the sandbox, once per build for that target, given the
//! target, and prints what the build needs, a line each:
//!
//! ```text
//! identity <text>      what the toolchain is: the cache key, however many lines
//! grant <absolute path> what the sandbox may read
//! linker <absolute path> what links the target's units
//! env <NAME>=<value>   for the target's build scripts
//! ```
//!
//! `identity` is the script's promise: it must change when the toolchain
//! does. That is what stands in for hashing the toolchain's bytes.

use anyhow::{bail, ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TargetProbe {
    pub identity: String,
    pub grants: Vec<PathBuf>,
    pub linker: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl TargetProbe {
    /// Run `script`, relative to `root`, for `target`.
    pub fn run(root: &Path, script: &str, target: &str) -> Result<Self> {
        let output = Command::new("sh")
            .arg(root.join(script))
            .arg(target)
            .current_dir(root)
            .output()
            .with_context(|| format!("running the probe {script}"))?;
        if !output.status.success() {
            bail!(
                "the probe {script} failed for {target}:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Self::parse(&String::from_utf8(output.stdout).context("the probe's output")?)
            .with_context(|| format!("reading the probe {script}"))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut probe = Self::default();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let (key, value) = line
                .split_once(' ')
                .with_context(|| format!("no value on the line `{line}`"))?;
            match key {
                "identity" => {
                    probe.identity.push_str(value);
                    probe.identity.push('\n');
                }
                "grant" => probe.grants.push(absolute(value)?),
                "linker" => probe.linker = Some(absolute(value)?),
                "env" => {
                    let (name, value) = value
                        .split_once('=')
                        .with_context(|| format!("no `=` in `{line}`"))?;
                    probe.env.push((name.to_string(), value.to_string()));
                }
                other => bail!("unknown line `{other}`"),
            }
        }
        ensure!(
            !probe.identity.is_empty(),
            "no `identity` line: nothing would key the build on the toolchain"
        );
        Ok(probe)
    }
}

fn absolute(path: &str) -> Result<PathBuf> {
    let path = PathBuf::from(path);
    ensure!(path.is_absolute(), "`{}` is not absolute", path.display());
    ensure!(path.exists(), "`{}` does not exist", path.display());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_script_says() {
        // Paths that exist on any host, Nix's build sandbox included (which
        // has no `/usr`): this test's own executable and its directory.
        let linker = std::env::current_exe().unwrap();
        let grant = linker.parent().unwrap().to_path_buf();
        let probe = TargetProbe::parse(&format!(
            "identity sdk 26\nidentity swift 6\ngrant {}\nlinker {}\nenv A=b=c\n",
            grant.display(),
            linker.display(),
        ))
        .unwrap();
        assert_eq!(probe.identity, "sdk 26\nswift 6\n");
        assert_eq!(probe.grants, [grant]);
        assert_eq!(probe.linker, Some(linker));
        assert_eq!(probe.env, [("A".to_string(), "b=c".to_string())]);
    }

    #[test]
    fn refuses_what_it_cannot_trust() {
        assert!(TargetProbe::parse("grant /usr\n").is_err(), "no identity");
        assert!(TargetProbe::parse("identity x\ngrant usr\n").is_err());
        assert!(TargetProbe::parse("identity x\ngrant /no/such/path\n").is_err());
        assert!(TargetProbe::parse("identity x\nfrobnicate y\n").is_err());
    }
}
