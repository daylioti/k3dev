//! Build script: ensures Linux binaries (k3dev-agent, k3dev-net, socat) exist in assets/.
//!
//! Asset resolution order for socat:
//!   1. Already exists as valid ELF → skip
//!   2. Download pre-built binary from GitHub releases
//!   3. Build from source via Docker
//!   4. Build from source natively (Linux with musl-tools)
//!   5. Create placeholder (macOS CI — compilation check only)
//!
//! k3dev-agent is always built from source (it's part of this repo).
//!
//! Override the download URL with K3DEV_ASSET_URL env var.

use std::path::{Path, PathBuf};
use std::process::Command;

const SOCAT_VERSION: &str = "1.8.1.3";
const GITHUB_REPO: &str = "daylioti/k3dev";

fn main() {
    let project_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let assets_dir = project_dir.join("assets");
    let agent_dir = project_dir.join("agent");
    let criproxy_dir = project_dir.join("criproxy");
    let net_dir = project_dir.join("net");

    std::fs::create_dir_all(&assets_dir).unwrap();

    // Determine which architectures we need
    let host_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let arches = ["aarch64", "x86_64"];

    for arch in &arches {
        let agent_path = assets_dir.join(format!("k3dev-agent-{}", arch));
        let criproxy_path = assets_dir.join(format!("k3dev-criproxy-{}", arch));
        let net_path = assets_dir.join(format!("k3dev-net-{}", arch));
        let socat_path = assets_dir.join(format!("socat-{}", arch));

        if *arch == host_arch {
            // Socat: download first, fallback to building from source
            if needs_build(&socat_path) {
                acquire_socat(&assets_dir, arch);
            }

            // Agent: build from source (it's part of this repo). Unlike socat,
            // its source lives here and changes, so a valid ELF is not enough —
            // rebuild whenever the source is newer than the asset.
            if needs_build(&agent_path) || helper_source_is_newer(&agent_dir, &agent_path) {
                build_helper(&agent_dir, &assets_dir, arch, "k3dev-agent");
            }

            // CRI filtering proxy: same story as the agent
            if needs_build(&criproxy_path) || helper_source_is_newer(&criproxy_dir, &criproxy_path)
            {
                build_helper(&criproxy_dir, &assets_dir, arch, "k3dev-criproxy");
            }

            if needs_build(&net_path) || helper_source_is_newer(&net_dir, &net_path) {
                build_helper(&net_dir, &assets_dir, arch, "k3dev-net");
            }
        } else {
            // Create placeholder for non-host arch (guarded by #[cfg(target_arch)])
            if !agent_path.exists() {
                std::fs::write(&agent_path, "placeholder").unwrap();
            }
            if !criproxy_path.exists() {
                std::fs::write(&criproxy_path, "placeholder").unwrap();
            }
            if !net_path.exists() {
                std::fs::write(&net_path, "placeholder").unwrap();
            }
            if !socat_path.exists() {
                std::fs::write(&socat_path, "placeholder").unwrap();
            }
        }

        // Rerun if assets change
        println!("cargo:rerun-if-changed={}", agent_path.display());
        println!("cargo:rerun-if-changed={}", criproxy_path.display());
        println!("cargo:rerun-if-changed={}", net_path.display());
        println!("cargo:rerun-if-changed={}", socat_path.display());
    }

    println!("cargo:rerun-if-changed=agent/src/main.rs");
    println!("cargo:rerun-if-changed=agent/Cargo.toml");
    println!("cargo:rerun-if-changed=criproxy/src/main.rs");
    println!("cargo:rerun-if-changed=criproxy/Cargo.toml");
    println!("cargo:rerun-if-changed=net/src");
    println!("cargo:rerun-if-changed=net/Cargo.toml");

    emit_version(&project_dir);
}

/// Embed the version as `K3DEV_VERSION`. Locally this is derived from git tags
/// so dev builds report an accurate version without hand-editing Cargo.toml. In
/// CI release builds the shallow checkout has no tags, so `git describe` fails
/// and we fall back to `CARGO_PKG_VERSION`, which the release workflow sets from
/// the pushed tag (this also covers cross-compilation containers, where host
/// env vars aren't forwarded but the mounted Cargo.toml is already patched).
fn emit_version(project_dir: &Path) {
    let version = git_describe(project_dir)
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap_or_default());
    println!("cargo:rustc-env=K3DEV_VERSION={}", version);

    // Rebuild when the checked-out commit or tags change so the embedded
    // version stays fresh.
    for rel in [".git/HEAD", ".git/packed-refs", ".git/refs/tags"] {
        let path = project_dir.join(rel);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

/// `git describe --tags` with the leading `v` stripped, or `None` when git is
/// unavailable or no tag is reachable (e.g. a shallow CI checkout).
fn git_describe(dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["describe", "--tags"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8(output.stdout).ok()?;
    let version = version.trim().trim_start_matches('v').trim();
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

/// Check if a binary needs to be (re)built: missing, placeholder, or not a valid ELF.
/// Is any helper source file newer than the built asset?
fn helper_source_is_newer(src_dir: &Path, asset: &Path) -> bool {
    let Ok(asset_mtime) = std::fs::metadata(asset).and_then(|m| m.modified()) else {
        return true;
    };

    let sources = std::fs::read_dir(src_dir.join("src"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    sources
        .chain([src_dir.join("Cargo.toml")])
        .filter_map(|file| std::fs::metadata(file).and_then(|m| m.modified()).ok())
        .any(|src_mtime| src_mtime > asset_mtime)
}

fn needs_build(path: &Path) -> bool {
    let Ok(data) = std::fs::read(path) else {
        return true;
    };
    // ELF magic: 0x7f ELF
    data.len() < 4 || &data[..4] != b"\x7fELF"
}

// ---------------------------------------------------------------------------
// Socat: download → Docker build → native build → placeholder
// ---------------------------------------------------------------------------

fn acquire_socat(assets_dir: &Path, arch: &str) {
    // 1. Try downloading pre-built binary from GitHub releases
    if try_download_socat(assets_dir, arch) {
        return;
    }

    // 2. Try Docker-based build
    if try_docker_build_socat(assets_dir, arch) {
        return;
    }

    // 3. Try native build (Linux only)
    if cfg!(target_os = "linux") && try_native_build_socat(assets_dir, arch) {
        return;
    }

    // 4. Create placeholder as last resort (e.g. macOS CI without Docker)
    let dest = assets_dir.join(format!("socat-{}", arch));
    std::fs::write(&dest, "placeholder").unwrap();
    println!(
        "cargo:warning=Could not download or build socat-{}. Created placeholder.",
        arch
    );
    println!("cargo:warning=Run the build-assets GitHub workflow to publish pre-built binaries,");
    println!("cargo:warning=or install Docker to build from source.");
}

fn try_download_socat(assets_dir: &Path, arch: &str) -> bool {
    let dest = assets_dir.join(format!("socat-{}", arch));
    let base_url = std::env::var("K3DEV_ASSET_URL").unwrap_or_else(|_| {
        format!(
            "https://github.com/{}/releases/download/socat-{}",
            GITHUB_REPO, SOCAT_VERSION
        )
    });
    let url = format!("{}/socat-{}", base_url, arch);

    println!("cargo:warning=Downloading socat-{} ...", arch);

    let status = Command::new("curl")
        .args([
            "-sSfL",
            "--connect-timeout",
            "10",
            "--max-time",
            "60",
            &url,
            "-o",
            dest.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    if let Ok(s) = status {
        if s.success() && !needs_build(&dest) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
            }
            println!("cargo:warning=Downloaded socat-{}", arch);
            return true;
        }
    }

    // Clean up partial/invalid download
    let _ = std::fs::remove_file(&dest);
    println!("cargo:warning=Download failed, falling back to building from source...");
    false
}

fn try_docker_build_socat(assets_dir: &Path, arch: &str) -> bool {
    if !docker_available() {
        return false;
    }

    println!(
        "cargo:warning=Building socat {} for {} via Docker...",
        SOCAT_VERSION, arch
    );

    let dest = assets_dir.join(format!("socat-{}", arch));
    let platform = match arch {
        "aarch64" => "linux/arm64",
        "x86_64" => "linux/amd64",
        _ => return false,
    };

    let status = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--platform",
            platform,
            "-v",
            &format!("{}:/out", assets_dir.display()),
            "alpine:3.25",
            "sh",
            "-c",
            &format!(
                "apk add -q build-base linux-headers && \
                 wget -q http://www.dest-unreach.org/socat/download/socat-{version}.tar.gz -O /tmp/socat.tar.gz && \
                 cd /tmp && tar xzf socat.tar.gz && cd socat-{version} && \
                 CFLAGS='-static -Os' LDFLAGS='-static -s' ./configure \
                   --disable-openssl --disable-readline --disable-libwrap --disable-fips \
                   >/dev/null 2>&1 && \
                 make -j$(nproc) >/dev/null 2>&1 && \
                 strip socat && \
                 cp socat /out/socat-{arch}",
                version = SOCAT_VERSION,
                arch = arch
            ),
        ])
        .status();

    if let Ok(s) = status {
        if s.success() && dest.exists() && !needs_build(&dest) {
            println!("cargo:warning=Built socat-{} (Docker)", arch);
            return true;
        }
    }

    false
}

fn try_native_build_socat(assets_dir: &Path, arch: &str) -> bool {
    println!(
        "cargo:warning=Building socat {} for {} natively...",
        SOCAT_VERSION, arch
    );

    let dest = assets_dir.join(format!("socat-{}", arch));
    let tmpdir = std::env::temp_dir().join(format!("k3dev-socat-build-{}", arch));
    let _ = std::fs::remove_dir_all(&tmpdir);
    std::fs::create_dir_all(&tmpdir).unwrap();

    // Download
    let dl = Command::new("curl")
        .args([
            "-sSfL",
            &format!(
                "http://www.dest-unreach.org/socat/download/socat-{}.tar.gz",
                SOCAT_VERSION
            ),
            "-o",
            tmpdir.join("socat.tar.gz").to_str().unwrap(),
        ])
        .status();
    if dl.map_or(true, |s| !s.success()) {
        return false;
    }

    // Extract and build
    let build_script = format!(
        "cd {tmp} && tar xzf socat.tar.gz && cd socat-{ver} && \
         CC=musl-gcc CFLAGS='-static -Os' LDFLAGS='-static -s' ./configure \
           --disable-openssl --disable-readline --disable-libwrap --disable-fips \
           >/dev/null 2>&1 && \
         make -j$(nproc) >/dev/null 2>&1 && \
         strip socat && \
         cp socat {dest}",
        tmp = tmpdir.display(),
        ver = SOCAT_VERSION,
        dest = dest.display()
    );

    let status = Command::new("sh").args(["-c", &build_script]).status();
    let _ = std::fs::remove_dir_all(&tmpdir);

    if let Ok(s) = status {
        if s.success() && dest.exists() && !needs_build(&dest) {
            println!("cargo:warning=Built socat-{} (native musl)", arch);
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------------------
// k3dev-agent: Docker build → native musl build → placeholder
// ---------------------------------------------------------------------------

/// Build one of this repo's helper binaries (agent, criproxy, net) as a
/// static musl executable and drop it in assets/.
fn build_helper(src_dir: &Path, assets_dir: &Path, arch: &str, bin: &str) {
    let target = format!("{}-unknown-linux-musl", arch);
    let dest = assets_dir.join(format!("{}-{}", bin, arch));

    println!("cargo:warning=Building {} for {} ...", bin, arch);

    // Try Docker-based build (works on macOS and Linux without musl toolchain)
    if try_docker_build_helper(src_dir, assets_dir, arch, bin) {
        return;
    }

    // Fallback: native musl build (Linux with musl-tools installed)
    let _ = Command::new("rustup")
        .args(["target", "add", &target])
        .status();

    let status = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--target",
            &target,
            "--manifest-path",
            src_dir.join("Cargo.toml").to_str().unwrap(),
        ])
        .status();

    if let Ok(s) = status {
        if s.success() {
            let built = src_dir
                .join("target")
                .join(&target)
                .join("release")
                .join(bin);
            if built.exists() {
                std::fs::copy(&built, &dest).unwrap();
                println!("cargo:warning=Built {}-{} (native musl)", bin, arch);
                return;
            }
        }
    }

    // Create placeholder as last resort (e.g. macOS CI without Docker)
    std::fs::write(&dest, "placeholder").unwrap();
    println!(
        "cargo:warning=Could not build {}-{}. Created placeholder.",
        bin, arch
    );
    println!("cargo:warning=Install Docker or musl-tools to build real binaries.");
}

fn try_docker_build_helper(src_dir: &Path, assets_dir: &Path, arch: &str, bin: &str) -> bool {
    if !docker_available() {
        return false;
    }

    let dest = assets_dir.join(format!("{}-{}", bin, arch));
    let platform = match arch {
        "aarch64" => "linux/arm64",
        "x86_64" => "linux/amd64",
        _ => return false,
    };

    let status = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--platform",
            platform,
            "-v",
            &format!("{}:/work", src_dir.display()),
            "-v",
            &format!("{}:/out", assets_dir.display()),
            "-w",
            "/work",
            "rust:1.100-alpine",
            "sh",
            "-c",
            &format!(
                "apk add -q musl-dev && \
                 cargo build --release && \
                 strip target/release/{bin} && \
                 cp target/release/{bin} /out/{bin}-{arch}",
                bin = bin,
                arch = arch
            ),
        ])
        .status();

    if let Ok(s) = status {
        if s.success() && dest.exists() && !needs_build(&dest) {
            println!("cargo:warning=Built {}-{} (Docker)", bin, arch);
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn docker_available() -> bool {
    Command::new("docker")
        .args(["info"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
