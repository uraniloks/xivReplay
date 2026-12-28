use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=distribution/assets/xivReplay.ico");
    println!("cargo:rerun-if-changed=distribution/build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let script = out.join("xivReplay.rc");
    let version = env!("CARGO_PKG_VERSION");
    let notes = format!("distribution/v{version}.md");
    println!("cargo:rerun-if-changed={notes}");
    let notes = fs::read_to_string(&notes).unwrap_or_default();
    let changes = notes
        .lines()
        .take_while(|line| !line.starts_with("## Как обновиться"))
        .filter_map(|line| line.strip_prefix("- "))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(out.join("changes.txt"), changes).expect("write update notes");
    let numeric = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    let resources = format!(
        r#"1 ICON "distribution/assets/xivReplay.ico"
1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEOS 0x40004
FILETYPE 1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "xivReplay\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "OriginalFilename", "xivReplay.exe\0"
            VALUE "ProductName", "xivReplay\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    fs::write(&script, resources).expect("write Windows resource script");
    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let object = out.join(if msvc { "xivReplay.res" } else { "xivReplay.o" });
    let status = if msvc {
        Command::new("rc.exe")
            .args(["/nologo", "/fo"])
            .arg(&object)
            .arg(&script)
            .status()
    } else {
        Command::new("windres")
            .args(["-O", "coff", "-i"])
            .arg(&script)
            .arg("-o")
            .arg(&object)
            .status()
    };
    match status {
        Ok(code) if code.success() => println!("cargo:rustc-link-arg={}", object.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("cargo:warning=Windows resource compiler missing. Only window and tray icons will be available.");
        }
        other => panic!("could not compile Windows resources: {other:?}"),
    }
}
