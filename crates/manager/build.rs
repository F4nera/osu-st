use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"));
    let (mut compiler, resource) = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let resource = out_dir.join("app-icon.res");
        let mut compiler = Command::new("rc.exe");
        compiler
            .args(["/nologo", "/fo"])
            .arg(&resource)
            .arg("app.rc");
        (compiler, resource)
    } else {
        let resource = out_dir.join("app-icon.o");
        let mut compiler = Command::new("windres");
        compiler
            .args(["-i", "app.rc", "-O", "coff", "-o"])
            .arg(&resource);
        (compiler, resource)
    };

    let status = compiler
        .current_dir("assets")
        .status()
        .unwrap_or_else(|err| panic!("cannot start {:?}: {err}", compiler.get_program()));
    assert!(
        status.success(),
        "failed to compile the Windows icon: {status}"
    );
    println!("cargo:rustc-link-arg-bin=osu-st={}", resource.display());
}
