fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-env-changed=CI");
    println!("cargo:rerun-if-env-changed=SPACEWIN_ALLOW_MISSING_RESOURCES");
    #[cfg(target_os = "windows")]
    embed_resources();
}

/// Embeds app.manifest (PerMonitorV2 DPI awareness, asInvoker) and the VERSIONINFO block
/// (FileVersion / ProductVersion from Cargo.toml, filled in by winresource).
///
/// Without the manifest the binaries run DPI-virtualised and tile at the wrong scale, so a
/// failed resource step stops release and CI builds. Local debug builds only warn, and
/// `SPACEWIN_ALLOW_MISSING_RESOURCES=1` turns the error back into a warning.
#[cfg(target_os = "windows")]
fn embed_resources() {
    let result = templated_manifest().and_then(|manifest| {
        let mut res = winresource::WindowsResource::new();
        res.set_manifest_file(&manifest);
        res.compile()
    });
    if let Err(err) = result {
        let strict = std::env::var("PROFILE").as_deref() == Ok("release")
            || std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "false");
        let allowed = std::env::var("SPACEWIN_ALLOW_MISSING_RESOURCES").as_deref() == Ok("1");
        if strict && !allowed {
            panic!(
                "failed to embed app.manifest / VERSIONINFO resources: {err}. \
                 If rc.exe is missing, install the Windows SDK, or set \
                 SPACEWIN_ALLOW_MISSING_RESOURCES=1 to build without them."
            );
        }
        println!("cargo:warning=failed to embed app.manifest resource: {err}");
    }
}

/// Writes app.manifest to OUT_DIR with its assemblyIdentity version set from Cargo.toml
/// (`MAJOR.MINOR.PATCH.0`), so the manifest cannot drift from the package version.
#[cfg(target_os = "windows")]
fn templated_manifest() -> std::io::Result<String> {
    let source = std::fs::read_to_string("app.manifest")?;
    let version = format!(
        "{}.{}.{}.0",
        std::env::var("CARGO_PKG_VERSION_MAJOR").unwrap_or_default(),
        std::env::var("CARGO_PKG_VERSION_MINOR").unwrap_or_default(),
        std::env::var("CARGO_PKG_VERSION_PATCH").unwrap_or_default(),
    );
    let manifest = set_assembly_version(&source, &version).ok_or_else(|| {
        std::io::Error::other("app.manifest has no <assemblyIdentity version=\"...\"> attribute")
    })?;
    let out_dir = std::env::var("OUT_DIR").map_err(std::io::Error::other)?;
    let path = std::path::Path::new(&out_dir).join("app.manifest");
    std::fs::write(&path, manifest)?;
    path.into_os_string()
        .into_string()
        .map_err(|_| std::io::Error::other("OUT_DIR is not valid Unicode"))
}

/// Replaces the value of the `version` attribute of the first `<assemblyIdentity` element.
#[cfg(target_os = "windows")]
fn set_assembly_version(manifest: &str, version: &str) -> Option<String> {
    let element = manifest.find("<assemblyIdentity")?;
    let end = element + manifest[element..].find('>')?;
    let attr = element + manifest[element..end].find(" version=\"")? + " version=\"".len();
    let close = attr + manifest[attr..end].find('"')?;
    Some(format!(
        "{}{}{}",
        &manifest[..attr],
        version,
        &manifest[close..]
    ))
}
