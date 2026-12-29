use diag_trace::{anyhow_loc, err_loc, loc_context};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const PROPS: &str = include_str!("msbuild_sccache.props");

pub fn executable() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("sccache.exe"))
        .find(|path| path.is_file())
}

#[loc_context(format!("Preparing MSBuild sccache in '{}'", binary.display()))]
pub fn prepare(binary: &Path) -> anyhow::Result<PathBuf> {
    let source = executable().ok_or_else(|| anyhow_loc!("sccache.exe missing from PATH"))?;
    let props = prepare_from(&std::path::absolute(binary)?, &source)?;
    // FileTracker follows descendants. Connect or start outside MSBuild, before
    // any tracked cl.exe can become the daemon's parent. --start-server alone
    // fails when a previous build already has a server.
    let output = std::process::Command::new(&source)
        .arg("--dist-status")
        .output()?;
    if !output.status.success() {
        return err_loc!(
            "Failed to prepare sccache server with '{}': {}: {}",
            source.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(props)
}

#[loc_context(format!("Installing '{}' as '{}'", source.display(), binary.join("repo-debug/compiler/cl.exe").display()))]
fn prepare_from(binary: &Path, source: &Path) -> anyhow::Result<PathBuf> {
    let dir = binary.join("repo-debug/compiler");
    fs::create_dir_all(&dir)?;
    // Concurrent builds may share a binary directory. Publish only complete files.
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("prepare.lock"))?;
    lock.lock()?;
    let props = dir.join("RepoDebugSccache.props");
    let compiler = dir.join("cl.exe");
    let bytes = fs::read(source)?;
    if !compiler.exists() || fs::read(&compiler)? != bytes {
        let staging = dir.join("cl.exe.tmp");
        fs::write(&staging, bytes)?;
        if let Err(e) = fs::rename(&staging, &compiler) {
            let _ = fs::remove_file(&staging);
            return Err(e).with_loc_context(|| format!("Replacing '{}'", compiler.display()));
        }
    }
    if !props.exists() || fs::read(&props)? != PROPS.as_bytes() {
        let staging = dir.join("RepoDebugSccache.props.tmp");
        fs::write(&staging, PROPS)?;
        fs::rename(&staging, &props).with_loc_context(|| format!("Publishing '{}'", props.display()))?;
    }
    Ok(props)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshes_compiler_but_preserves_user_props() -> anyhow::Result<()> {
        let binary = std::env::temp_dir().join(format!("repo-debug-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&binary)?;
        let source = binary.join("sccache.exe");
        let props = binary.join("Directory.Build.props");
        let compiler = binary.join("repo-debug/compiler/cl.exe");
        fs::write(&source, "v1")?;
        fs::write(&props, "<Project />")?;
        let generated = prepare_from(&binary, &source)?;
        assert_eq!(generated, binary.join("repo-debug/compiler/RepoDebugSccache.props"));
        assert_eq!(fs::read_to_string(&generated)?, PROPS);
        assert_eq!(fs::read_to_string(&compiler)?, "v1");
        fs::write(&source, "v2")?;
        prepare_from(&binary, &source)?;
        assert_eq!(fs::read_to_string(&compiler)?, "v2");
        assert_eq!(fs::read_to_string(props)?, "<Project />");
        fs::remove_dir_all(binary)?;
        Ok(())
    }
}
