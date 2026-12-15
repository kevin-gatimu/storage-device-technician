fn main() {
    #[cfg(windows)]
    {
        // Embed requireAdministrator UAC manifest in release builds (and when SDT_REQUIRE_ADMIN=1)
        // so the installed desktop app always launches elevated for raw disk access while keeping
        // `cargo test` runnable in standard non-elevated developer shells.
        let require_admin = std::env::var("PROFILE").as_deref() == Ok("release")
            || std::env::var("SDT_REQUIRE_ADMIN").as_deref() == Ok("1");

        if require_admin {
            let windows = tauri_build::WindowsAttributes::new().app_manifest(
                r#"
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#,
            );
            tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
                .expect("failed to run tauri-build");
            return;
        }
    }

    tauri_build::build();
}
