//! A program in JS calls Max's tools by the guest's `maxx`: a script as
//! a turn's `node <<'EOF'` runs one, with `tools` imported from
//! `nix/tools.js`, the `maxx` this crate builds and no max behind it.
//! What a tool does at the bus is tested against max, in
//! `crates/max/src/vm/bus.rs`.

#![expect(clippy::unwrap_used, reason = "a test, whose helpers are no `#[test]`")]

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const TOOLS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../nix/tools.js");

struct Ran {
    status: i32,
    stdout: String,
    stderr: String,
}

/// A conversation's directory of the test's own, and a call's.
struct Guest {
    dir: PathBuf,
}

impl Guest {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("max-program-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        std::fs::create_dir_all(dir.join("max-call-1")).unwrap();
        Self { dir }
    }

    fn work(&self) -> PathBuf {
        self.dir.join("work")
    }

    fn call(&self) -> PathBuf {
        self.dir.join("max-call-1")
    }

    /// Runs `code` as a script given to Node on its input, after the
    /// import of `tools`; in a call of a turn's if `in_call`.
    fn run(&self, code: &str, in_call: bool) -> Ran {
        let mut command = Command::new("node");
        command
            .current_dir(self.work())
            .env("MAXX_COMMAND", env!("CARGO_BIN_EXE_maxx"))
            .env("MAX_WORK", self.work())
            .env("MAX_BUS", self.dir.join("no-bus.sock"))
            .env_remove("MAX_CALL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if in_call {
            command.env("MAX_CALL", self.call());
        }
        let mut node = command.spawn().expect("node runs the script");
        let input = format!("import {{ tools, request }} from {TOOLS:?};\n{code}");
        node.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = node.wait_with_output().unwrap();
        Ran {
            status: out.status.code().unwrap(),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// What the call's programs left for the model to see.
    fn shown(&self) -> Vec<serde_json::Value> {
        let shown = std::fs::read_to_string(self.call().join("shown")).unwrap_or_default();
        shown
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What a script printed as its last line, which it gives as JSON.
fn printed(ran: &Ran) -> serde_json::Value {
    assert_eq!(ran.status, 0, "{}\n{}", ran.stdout, ran.stderr);
    serde_json::from_str(ran.stdout.trim_end()).unwrap()
}

#[test]
fn a_script_calls_tools_by_maxx() {
    let guest = Guest::new("calls");
    std::fs::write(guest.work().join("a.png"), b"x").unwrap();

    // A call's value, and what it left for the model: a file by its path,
    // and a picture's bytes as a file of the call's own.
    let code = "const file = await tools.show({path: 'a.png'});\n\
                const bytes = await tools.show(new Uint8Array([1, 2, 3]));\n\
                console.log(JSON.stringify([file, bytes]));";
    let shown = printed(&guest.run(code, true));
    assert_eq!(shown[0], serde_json::json!({ "path": "/work/a.png" }));
    let scratch = shown[1]["path"].as_str().unwrap();
    assert!(
        scratch.starts_with("/work/.max/shown/max-call-1/"),
        "{scratch}"
    );
    let written = guest.work().join(scratch.strip_prefix("/work/").unwrap());
    assert_eq!(std::fs::read(written).unwrap(), [1, 2, 3]);
    let left = [
        serde_json::json!({ "kind": "image", "path": "/work/a.png" }),
        serde_json::json!({ "kind": "image", "path": scratch }),
    ];
    assert_eq!(guest.shown(), left);

    // A failure is thrown as a ToolError, which a script that doesn't
    // catch it ends by, and is an outcome by request().
    let ran = guest.run("await tools.show({path: 'nope.png'});", true);
    assert_eq!(ran.status, 1);
    assert!(
        ran.stderr
            .contains("ToolError: show: nope.png doesn't exist (not_found)\n"),
        "{}",
        ran.stderr
    );
    let code = "const codes = [];\n\
                for (const [name, args] of [['show', {path: 'nope.png'}], ['show', new Uint8Array(1)], \
                ['nope', {}], ['history', {}], ['events', {}]]) {\n\
                  const outcome = await request(name, args);\n\
                  codes.push(outcome.ok ? 'ok' : outcome.error.code);\n\
                }\n\
                console.log(JSON.stringify(codes));";
    // Outside a call nobody sees a picture; no tool is named so; nothing
    // answers at the bus; a stream is no call.
    let codes = printed(&guest.run(code, false));
    let expected = [
        "unavailable",
        "unavailable",
        "bad_arguments",
        "unreachable",
        "bad_arguments",
    ];
    assert_eq!(codes, serde_json::json!(expected));
}
