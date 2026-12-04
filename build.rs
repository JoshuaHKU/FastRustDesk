#[cfg(windows)]
fn build_windows() {
    let file = "src/platform/windows.cc";
    let file2 = "src/platform/windows_delete_test_cert.cc";
    cc::Build::new().file(file).file(file2).compile("windows");
    println!("cargo:rustc-link-lib=WtsApi32");
    println!("cargo:rerun-if-changed={}", file);
    println!("cargo:rerun-if-changed={}", file2);
}

#[cfg(target_os = "macos")]
fn build_mac() {
    let file = "src/platform/macos.mm";
    let mut b = cc::Build::new();
    if let Ok(os_version::OsVersion::MacOS(v)) = os_version::detect() {
        let v = v.version;
        if v.contains("10.14") {
            b.flag("-DNO_InputMonitoringAuthStatus=1");
        }
    }
    b.flag("-std=c++17").file(file).compile("macos");
    println!("cargo:rerun-if-changed={}", file);

    // FastRustDesk: virtual displays (src/vdisplay.rs). Plain Objective-C with ARC,
    // kept apart from macos.mm, which is Objective-C++ without ARC.
    let vd = "src/platform/macos_vdisplay.m";
    // FastRustDesk 1.6.0: privacy-screen helpers (notice window, lock), same flags.
    let fast = "src/platform/macos_fast.m";
    cc::Build::new()
        .file(vd)
        .file(fast)
        .flag("-fobjc-arc")
        .flag("-fmodules")
        .compile("macos_vdisplay");
    for fw in ["Foundation", "AppKit", "CoreGraphics", "IOKit"] {
        println!("cargo:rustc-link-lib=framework={}", fw);
    }
    println!("cargo:rerun-if-changed={}", vd);
    println!("cargo:rerun-if-changed={}", fast);
}

#[cfg(all(windows, feature = "inline"))]
fn build_manifest() {
    use std::io::Write;
    if std::env::var("PROFILE").unwrap() == "release" {
        let mut res = winres::WindowsResource::new();
        res.set_icon("res/icon.ico")
            .set_language(winapi::um::winnt::MAKELANGID(
                winapi::um::winnt::LANG_ENGLISH,
                winapi::um::winnt::SUBLANG_ENGLISH_US,
            ))
            .set_manifest_file("res/manifest.xml");
        match res.compile() {
            Err(e) => {
                write!(std::io::stderr(), "{}", e).unwrap();
                std::process::exit(1);
            }
            Ok(_) => {}
        }
    }
}

fn install_android_deps() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os != "android" {
        return;
    }
    let mut target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    if target_arch == "x86_64" {
        target_arch = "x64".to_owned();
    } else if target_arch == "x86" {
        target_arch = "x86".to_owned();
    } else if target_arch == "aarch64" {
        target_arch = "arm64".to_owned();
    } else {
        target_arch = "arm".to_owned();
    }
    let target = format!("{}-android", target_arch);
    let vcpkg_root = std::env::var("VCPKG_ROOT").unwrap();
    let mut path: std::path::PathBuf = vcpkg_root.into();
    if let Ok(vcpkg_root) = std::env::var("VCPKG_INSTALLED_ROOT") {
        path = vcpkg_root.into();
    } else {
        path.push("installed");
    }
    path.push(target);
    println!(
        "cargo:rustc-link-search={}",
        path.join("lib").to_str().unwrap()
    );
    println!("cargo:rustc-link-lib=ndk_compat");
    println!("cargo:rustc-link-lib=oboe");
    println!("cargo:rustc-link-lib=c++");
    println!("cargo:rustc-link-lib=OpenSLES");
}

/// FastRustDesk 1.7.0: the build number (`+74` of pubspec `1.6.0+74`) becomes
/// `FAST_BUILD`, which fast_update.rs compares with published releases.
/// `FAST_RELEASE_PUBKEY` (release public key, base64) is read with `option_env!`
/// there; without it the updater is compiled out in effect.
fn fast_build_env() {
    println!("cargo:rerun-if-changed=flutter/pubspec.yaml");
    println!("cargo:rerun-if-env-changed=FAST_RELEASE_PUBKEY");
    println!("cargo:rerun-if-env-changed=FAST_API_CA");
    let build = std::fs::read_to_string("flutter/pubspec.yaml")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("version:"))
                .and_then(|l| l.split('+').nth(1))
                .map(|b| b.trim().to_owned())
        })
        .filter(|b| b.parse::<u32>().is_ok())
        .unwrap_or_else(|| "0".to_owned());
    println!("cargo:rustc-env=FAST_BUILD={build}");
}

fn main() {
    hbb_common::gen_version();
    fast_build_env();
    install_android_deps();
    #[cfg(all(windows, feature = "inline"))]
    build_manifest();
    #[cfg(windows)]
    build_windows();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os == "macos" {
        #[cfg(target_os = "macos")]
        build_mac();
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
