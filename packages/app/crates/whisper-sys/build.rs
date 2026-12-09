use std::env;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set"));
    let target = env::var("TARGET").expect("TARGET is set");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let is_release = env::var("PROFILE").as_deref() == Ok("release");
    let metal_enabled = env::var_os("CARGO_FEATURE_METAL").is_some();

    emit_rerun_directives(&manifest_dir);

    let mut config = cmake::Config::new(&manifest_dir);
    config
        .build_target("whisper_bridge")
        .pic(true)
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("WHISPER_ALL_WARNINGS", "OFF")
        .define("WHISPER_ALL_WARNINGS_3RD_PARTY", "OFF")
        .define("WHISPER_BUILD_TESTS", "OFF")
        .define("WHISPER_BUILD_EXAMPLES", "OFF")
        .define("WHISPER_BUILD_SERVER", "OFF")
        .define("GGML_OPENMP", "OFF")
        .define("GGML_CCACHE", "OFF");

    if is_release {
        config.profile("Release");
        config.define("CMAKE_BUILD_TYPE", "Release");
    } else {
        // Keep ggml optimized in debug builds so dev transcription stays responsive.
        config.profile("RelWithDebInfo");
        config.define("CMAKE_BUILD_TYPE", "RelWithDebInfo");
    }

    if target_os == "windows" {
        config.cxxflag("/utf-8");
        config.define("GGML_METAL", "OFF");
        config.define("GGML_BLAS", "OFF");
    } else if target_os == "macos" {
        // Default to portable Apple Silicon / x86_64 binaries unless overridden.
        config.define("GGML_NATIVE", "OFF");
        config.define("GGML_BLAS", "ON");
        let osx_arch = match target_arch.as_str() {
            "aarch64" => "arm64",
            "x86_64" => "x86_64",
            other => other,
        };
        config.define("CMAKE_OSX_ARCHITECTURES", osx_arch);
        if let Ok(deploy) = env::var("MACOSX_DEPLOYMENT_TARGET")
            && !deploy.is_empty()
        {
            config.define("CMAKE_OSX_DEPLOYMENT_TARGET", deploy);
        }
        if metal_enabled {
            config.define("GGML_METAL", "ON");
            config.define("GGML_METAL_NDEBUG", "ON");
            config.define("GGML_METAL_EMBED_LIBRARY", "ON");
        } else {
            config.define("GGML_METAL", "OFF");
        }
    } else {
        config.define("GGML_METAL", "OFF");
        config.define("GGML_BLAS", "OFF");
    }

    // Forward explicit WHISPER_* / GGML_* overrides and allowlisted CMake
    // compiler flag overrides (used by Windows CI / bundle-windows.ps1).
    for (key, value) in env::vars() {
        let allowed_cmake = matches!(
            key.as_str(),
            "CMAKE_C_FLAGS_RELEASE"
                | "CMAKE_CXX_FLAGS_RELEASE"
                | "CMAKE_C_FLAGS_RELWITHDEBINFO"
                | "CMAKE_CXX_FLAGS_RELWITHDEBINFO"
        );
        if key.starts_with("WHISPER_") || key.starts_with("GGML_") || allowed_cmake {
            println!("cargo:rerun-if-env-changed={key}");
            config.define(&key, &value);
        }
    }

    let destination = config.build();
    add_link_search_paths(&out_dir.join("build"));
    println!("cargo:rustc-link-search=native={}", destination.display());

    // Static archives in topological dependency order (required by GNU ld).
    println!("cargo:rustc-link-lib=static=whisper_bridge");
    println!("cargo:rustc-link-lib=static=whisper");
    println!("cargo:rustc-link-lib=static=ggml");
    println!("cargo:rustc-link-lib=static=ggml-cpu");
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=static=ggml-blas");
        if metal_enabled {
            println!("cargo:rustc-link-lib=static=ggml-metal");
        }
    }
    println!("cargo:rustc-link-lib=static=ggml-base");

    if let Some(cpp_stdlib) = cpp_link_stdlib(&target) {
        println!("cargo:rustc-link-lib=dylib={cpp_stdlib}");
    }
    if target_os == "windows" {
        println!("cargo:rustc-link-lib=advapi32");
    }
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=framework=Accelerate");
        if metal_enabled {
            println!("cargo:rustc-link-lib=framework=Foundation");
            println!("cargo:rustc-link-lib=framework=Metal");
            println!("cargo:rustc-link-lib=framework=MetalKit");
        }
    }
}

fn emit_rerun_directives(manifest_dir: &Path) {
    println!("cargo:rerun-if-changed=CMakeLists.txt");
    watch_tree(&manifest_dir.join("bridge"));
    watch_tree(&manifest_dir.join("whisper.cpp"));
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    for key in [
        "GGML_NATIVE",
        "GGML_SSE42",
        "GGML_AVX",
        "GGML_AVX2",
        "GGML_FMA",
        "GGML_F16C",
        "GGML_BMI2",
        "GGML_AVX_VNNI",
        "GGML_AVX512",
        "GGML_AVX512_VBMI",
        "GGML_AVX512_VNNI",
        "GGML_AVX512_BF16",
        "CMAKE_C_FLAGS_RELEASE",
        "CMAKE_CXX_FLAGS_RELEASE",
        "CMAKE_C_FLAGS_RELWITHDEBINFO",
        "CMAKE_CXX_FLAGS_RELWITHDEBINFO",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }
}

fn watch_tree(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    println!("cargo:rerun-if-changed={}", dir.display());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                watch_tree(&path);
            } else {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

fn add_link_search_paths(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    println!("cargo:rustc-link-search=native={}", dir.display());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                add_link_search_paths(&path);
            }
        }
    }
}

fn cpp_link_stdlib(target: &str) -> Option<&'static str> {
    if target.contains("msvc") {
        None
    } else if target.contains("apple") || target.contains("freebsd") || target.contains("openbsd") {
        Some("c++")
    } else if target.contains("android") {
        Some("c++_shared")
    } else {
        Some("stdc++")
    }
}
