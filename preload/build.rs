use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=src/translator.c");
    println!("cargo:rerun-if-changed=src/protocol.h");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu")
    {
        return;
    }

    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let binseq = env::var_os("CARGO_FEATURE_BINSEQ_BACKEND").is_some();
    let name = if binseq {
        "libsfasta_translator.so"
    } else {
        "libsfasta_translator_no_binseq.so"
    };
    let library = output.join(name);
    let mut compiler = cc::Build::new().get_compiler().to_command();
    compiler
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-fPIC",
            "-shared",
            "-Wl,-z,defs",
        ])
        .arg("-o")
        .arg(&library)
        .arg("src/translator.c")
        .arg("-ldl");
    if binseq {
        compiler.arg("-DSFASTA_BINSEQ");
    }
    assert!(
        compiler.status().unwrap().success(),
        "build SFASTA interposer"
    );

    // OUT_DIR is profile/build/preload-<hash>/out. Keep the shared object beside sfa.
    let profile = output.ancestors().nth(3).unwrap();
    let pending = profile
        .join(format!(".libsfasta_translator.{}.so", std::process::id()));
    std::fs::copy(library, &pending).unwrap();
    std::fs::rename(pending, profile.join(name)).unwrap();
}
