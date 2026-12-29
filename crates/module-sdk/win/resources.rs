//! Сведения о версии, значок и манифест программы Windows. Подключается из `build.rs` агента
//! и модулей. Название, описание и версия берутся из их `Cargo.toml`.

use std::{env, fs, path::Path, process::Command};

/// `agent`: UTF-8 как кодовая страница процесса, в том числе `CP_OEMCP`, и всё для окна.
pub fn embed(agent: bool) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/module-sdk/win");
    let ico = dir.join("homectl.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", dir.display());
    let var = |name: &str| env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" {
        return;
    }
    let out = var("OUT_DIR");
    let out = Path::new(&out);
    let manifest = out.join("app.manifest");
    fs::write(&manifest, app_manifest(agent)).unwrap();

    let name = var("CARGO_PKG_NAME");
    let about = var("CARGO_PKG_DESCRIPTION");
    let version = var("CARGO_PKG_VERSION");
    let [major, minor, patch] =
        ["MAJOR", "MINOR", "PATCH"].map(|p| var(&format!("CARGO_PKG_VERSION_{p}")));
    // Компилятор ресурсов понимает прямую косую черту, а обратную счёл бы началом кода.
    let path = |p: &Path| p.display().to_string().replace('\\', "/");
    let rc = format!(
        r#"#pragma code_page(65001)
1 ICON "{ico}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "041904b0"
    BEGIN
      VALUE "CompanyName", "fedorenko.tech"
      VALUE "ProductName", "Astward Remote"
      VALUE "FileDescription", "{about}"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "InternalName", "{name}"
      VALUE "OriginalFilename", "{name}.exe"
      VALUE "LegalCopyright", "fedorenko.tech"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x419, 1200
  END
END
"#,
        ico = path(&ico),
        manifest = path(&manifest),
    );
    let source = out.join("app.rc");
    fs::write(&source, rc).unwrap();

    if var("CARGO_CFG_TARGET_ENV") == "msvc" {
        // Без Windows SDK в PATH программа собирается, просто без этих сведений.
        let res = out.join("app.res");
        let built = ["rc.exe", "llvm-rc"].iter().any(|tool| {
            let mut c = Command::new(tool);
            c.args(["/nologo", "/fo"]).arg(&res).arg(&source);
            c.status().is_ok_and(|s| s.success())
        });
        if built {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        } else {
            println!("cargo:warning=rc.exe не найден: программа без сведений о версии");
        }
        return;
    }
    let object = out.join("app.o");
    let done = ["x86_64-w64-mingw32-windres", "windres"]
        .iter()
        .any(|tool| {
            let mut c = Command::new(tool);
            c.args(["-c", "65001", "-O", "coff", "-i"]).arg(&source);
            c.arg("-o").arg(&object);
            c.status().is_ok_and(|s| s.success())
        });
    // Он ставится вместе с компоновщиком, без которого этой сборки не будет.
    assert!(done, "windres не найден или не собрал ресурсы");
    println!("cargo:rustc-link-arg-bins={}", object.display());
}

fn app_manifest(agent: bool) -> String {
    let settings = if agent {
        r#"
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </windowsSettings>
  </application>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>"#
    } else {
        ""
    };
    // Библиотеки из таблицы импорта система загружает до `main` и сначала ищет рядом с программой:
    // подброшенная в «Загрузки» сработала бы с правами администратора.
    let dlls: String = include_str!("dlls.txt")
        .lines()
        .map(|n| format!("\n  <file name=\"{n}\" loadFrom=\"%SystemRoot%\\system32\\{n}\"/>"))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>{settings}{dlls}
</assembly>
"#
    )
}
