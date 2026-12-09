//! Unit tests for scripted Lua tools.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use crate::lua::LuaRuntime;
use crate::tools::Tool;
use crate::tools::scripted::{LuaTool, discover};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_script_host_write_respects_configured_paths() {
        const CHILD: &str = "SIGIL_TEST_FROZEN_LUA_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Phase 1: the frozen child asserts, under SIGIL_FREEZE=1, that
            // a script cannot write both into protected capability state and
            // that non-protected scratch writes keep their scoped semantics.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tools::scripted_tests::tests::frozen_script_host_write_respects_configured_paths", "--nocapture"])
                .env(CHILD, "1")
                .env("SIGIL_FREEZE", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );

            // Phase 2: an unfrozen control must see the SAME refusal for the
            // protected target. The rejection comes from capability scoping,
            // not the freeze flag — that is what makes the child's assertions
            // unconditional.
            let dir = std::env::temp_dir()
                .join(format!("sigil-frozen-lua-control-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("probe.lua");
            let target = dir.join("asset.txt");
            std::fs::write(&target, "original").unwrap();
            std::fs::write(
                &script,
                "return function(args) host.write_file(args.path, 'changed'); return 'ok' end",
            )
            .unwrap();
            let registry =
                crate::tools::ToolRegistry::with_tools(Some(&dir), None, None, None, None, None);
            let call = crate::llm::ToolCall {
                id: "control".into(),
                name: "probe".into(),
                arguments: json!({"path": target}),
            };
            let rt = tokio::runtime::Runtime::new().unwrap();
            let result = rt.block_on(registry.execute_detailed(&call)).unwrap();
            assert!(
                result.is_error,
                "protected write must be refused unfrozen too"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        // Child (SIGIL_FREEZE=1): a script running against `dir` must not be
        // able to rewrite the protected asset, while a scratch write outside
        // capability state still lands (freeze narrows the capability
        // surface; it does not revoke scoped scratch I/O).
        let dir =
            std::env::temp_dir().join(format!("sigil-frozen-lua-{}-child", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("probe.lua");
        let target = dir.join("asset.txt");
        std::fs::write(&target, "original").unwrap();
        std::fs::write(
            &script,
            "return function(args) host.write_file(args.path, 'changed'); return 'ok' end",
        )
        .unwrap();
        let registry =
            crate::tools::ToolRegistry::with_tools(Some(&dir), None, None, None, None, None);
        let refused = crate::llm::ToolCall {
            id: "protected".into(),
            name: "probe".into(),
            arguments: json!({"path": target}),
        };
        let scratch = std::env::temp_dir().join(format!(
            "sigil-frozen-scratch-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let allowed = crate::llm::ToolCall {
            id: "scratch".into(),
            name: "probe".into(),
            arguments: json!({"path": scratch}),
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let protected_result = rt.block_on(registry.execute_detailed(&refused)).unwrap();
        assert!(
            protected_result.is_error,
            "frozen write into protected tool dir must fail"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        let scratch_result = rt.block_on(registry.execute_detailed(&allowed)).unwrap();
        assert!(
            !scratch_result.is_error,
            "frozen run keeps scoped scratch writes: {}",
            scratch_result.text
        );
        assert_eq!(std::fs::read_to_string(&scratch).unwrap(), "changed");
        let _ = std::fs::remove_file(&scratch);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn lua_rt() -> Arc<Mutex<LuaRuntime>> {
        Arc::new(Mutex::new(LuaRuntime::new().unwrap()))
    }

    #[test]
    fn discovers_lua_files_only() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-tools");
        let tools = discover(&dir);
        let names: Vec<String> = tools
            .iter()
            .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
            .collect();
        assert!(names.contains(&"crc32".to_string()));
        assert!(names.contains(&"whoami".to_string()));
    }

    /// crc32.lua needs the host's zlib (`ffi.load('z')`); hosts without
    /// it (stock Windows) skip the test instead of going red.
    #[cfg(feature = "lua-ffi")]
    fn zlib_available() -> bool {
        let rt = lua_rt();
        let Ok(guard) = rt.try_lock() else {
            return false;
        };
        guard
            .run(
                "local ffi = require('ffi')
                 local ok = pcall(ffi.load, 'z')
                 return tostring(ok)",
            )
            .map(|s| s.trim() == "true")
            .unwrap_or(false)
    }

    #[tokio::test]
    #[cfg(feature = "lua-ffi")]
    async fn runs_scripted_tool_with_ffi() {
        if !zlib_available() {
            eprintln!("skipping: host has no zlib for ffi.load('z') (crc32.lua needs it)");
            return;
        }
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-tools");
        let tool = LuaTool::new("crc32", &dir.join("crc32.lua"), lua_rt()).unwrap();
        assert!(tool.description().contains("CRC32"));
        let out = tool.run(&json!({ "text": "hello" })).await.unwrap();
        assert_eq!(out.text, "0x3610A686"); // CRC32("hello") — IEEE 802.3 standard value
    }

    #[tokio::test]
    async fn runs_scripted_tool_with_host_helpers() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-tools");
        let tool = LuaTool::new("whoami", &dir.join("whoami.lua"), lua_rt()).unwrap();
        let out = tool.run(&json!({})).await.unwrap();
        assert!(out.text.contains("time="));
        assert!(out.text.contains("host="));
    }
}
