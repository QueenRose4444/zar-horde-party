use std::env;
use std::fs;
use std::path::PathBuf;

/// Exact export table of Windows System32\winhttp.dll (92 exports).
const WINHTTP_EXPORTS: &[&str] = &[
    "DllCanUnloadNow",
    "DllGetClassObject",
    "Private1",
    "SvchostPushServiceGlobals",
    "WinHttpAddRequestHeaders",
    "WinHttpAddRequestHeadersEx",
    "WinHttpAutoProxySvcMain",
    "WinHttpCheckPlatform",
    "WinHttpCloseHandle",
    "WinHttpConnect",
    "WinHttpConnectionDeletePolicyEntries",
    "WinHttpConnectionDeletePolicyEntriesByAppSid",
    "WinHttpConnectionDeleteProxyInfo",
    "WinHttpConnectionFreeNameList",
    "WinHttpConnectionFreeProxyInfo",
    "WinHttpConnectionFreeProxyList",
    "WinHttpConnectionGetNameList",
    "WinHttpConnectionGetProxyInfo",
    "WinHttpConnectionGetProxyList",
    "WinHttpConnectionOnlyConvert",
    "WinHttpConnectionOnlyReceive",
    "WinHttpConnectionOnlySend",
    "WinHttpConnectionSetPolicyEntries",
    "WinHttpConnectionSetProxyInfo",
    "WinHttpConnectionUpdateIfIndexTable",
    "WinHttpCrackUrl",
    "WinHttpCreateProxyList",
    "WinHttpCreateProxyManager",
    "WinHttpCreateProxyResolver",
    "WinHttpCreateProxyResult",
    "WinHttpCreateUiCompatibleProxyString",
    "WinHttpCreateUrl",
    "WinHttpDetectAutoProxyConfigUrl",
    "WinHttpFreeProxyResult",
    "WinHttpFreeProxyResultEx",
    "WinHttpFreeProxySettings",
    "WinHttpFreeProxySettingsEx",
    "WinHttpFreeQueryConnectionGroupResult",
    "WinHttpGetDefaultProxyConfiguration",
    "WinHttpGetIEProxyConfigForCurrentUser",
    "WinHttpGetProxyForUrl",
    "WinHttpGetProxyForUrlEx",
    "WinHttpGetProxyForUrlEx2",
    "WinHttpGetProxyForUrlHvsi",
    "WinHttpGetProxyResult",
    "WinHttpGetProxyResultEx",
    "WinHttpGetProxySettingsEx",
    "WinHttpGetProxySettingsResultEx",
    "WinHttpGetProxySettingsVersion",
    "WinHttpGetTunnelSocket",
    "WinHttpOpen",
    "WinHttpOpenRequest",
    "WinHttpPacJsWorkerMain",
    "WinHttpProbeConnectivity",
    "WinHttpProtocolCompleteUpgrade",
    "WinHttpProtocolReceive",
    "WinHttpProtocolSend",
    "WinHttpQueryAuthSchemes",
    "WinHttpQueryConnectionGroup",
    "WinHttpQueryDataAvailable",
    "WinHttpQueryHeaders",
    "WinHttpQueryHeadersEx",
    "WinHttpQueryOption",
    "WinHttpReadData",
    "WinHttpReadDataEx",
    "WinHttpReadProxySettings",
    "WinHttpReadProxySettingsHvsi",
    "WinHttpReceiveResponse",
    "WinHttpRefreshProxySettings",
    "WinHttpRegisterProxyChangeNotification",
    "WinHttpResetAutoProxy",
    "WinHttpResolverGetProxyForUrl",
    "WinHttpSaveProxyCredentials",
    "WinHttpSendRequest",
    "WinHttpSetCredentials",
    "WinHttpSetDefaultProxyConfiguration",
    "WinHttpSetOption",
    "WinHttpSetProxySettingsPerUser",
    "WinHttpSetSecureLegacyServersAppCompat",
    "WinHttpSetStatusCallback",
    "WinHttpSetTimeouts",
    "WinHttpTimeFromSystemTime",
    "WinHttpTimeToSystemTime",
    "WinHttpUnregisterProxyChangeNotification",
    "WinHttpWebSocketClose",
    "WinHttpWebSocketCompleteUpgrade",
    "WinHttpWebSocketQueryCloseStatus",
    "WinHttpWebSocketReceive",
    "WinHttpWebSocketSend",
    "WinHttpWebSocketShutdown",
    "WinHttpWriteData",
    "WinHttpWriteProxySettings",
];

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let count = WINHTTP_EXPORTS.len();

    // Generate winhttp.def mapping each real export name to our asm jump stub.
    let mut def = String::from("LIBRARY winhttp\nEXPORTS\n");
    for name in WINHTTP_EXPORTS {
        def.push_str(&format!("    {name}=zar_proxy_{name}\n"));
    }
    let def_path = out_dir.join("winhttp.def");
    fs::write(&def_path, def).unwrap();

    // Generate Rust array of export names + x86-64 jump stubs referencing REAL_WINHTTP_FNS.
    let mut rs = String::new();
    rs.push_str(&format!("pub const WINHTTP_EXPORT_COUNT: usize = {count};\n"));
    rs.push_str("pub const WINHTTP_EXPORT_NAMES: [&[u8]; WINHTTP_EXPORT_COUNT] = [\n");
    for name in WINHTTP_EXPORTS {
        rs.push_str(&format!("    b\"{name}\\0\",\n"));
    }
    rs.push_str("];\n\n");

    rs.push_str("#[cfg(target_arch = \"x86_64\")]\n");
    rs.push_str("core::arch::global_asm!(\n");
    for (idx, name) in WINHTTP_EXPORTS.iter().enumerate() {
        let offset = idx * 8;
        rs.push_str(&format!(
            "    \".globl zar_proxy_{name}\",\n    \"zar_proxy_{name}:\",\n    \"jmp qword ptr [rip + REAL_WINHTTP_FNS + {offset}]\",\n"
        ));
    }
    rs.push_str(");\n");

    fs::write(out_dir.join("winhttp_stubs.rs"), rs).unwrap();

    // Only pass /DEF when building the cdylib for Windows MSVC.
    let target = env::var("TARGET").unwrap_or_default();
    if target.contains("windows-msvc") {
        println!("cargo:rustc-cdylib-link-arg=/DEF:{}", def_path.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
}
