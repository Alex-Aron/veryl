#![allow(unnameable_test_items)]

use crate::Backend;
use serde_json::{Value, json};
use std::env;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tower_lsp_server::jsonrpc::{Id, Request, Response};
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer, LspService, Server};

struct TestServer {
    req_stream: DuplexStream,
    res_stream: DuplexStream,
    recv_buf: Vec<u8>,
}

impl TestServer {
    fn new<F, S>(init: F) -> Self
    where
        F: FnOnce(Client) -> S,
        S: LanguageServer,
    {
        let (req_client, req_server) = tokio::io::duplex(1024);
        let (res_server, res_client) = tokio::io::duplex(1024);

        let (service, socket) = LspService::new(init);

        tokio::spawn(Server::new(req_server, res_server, socket).serve(service));

        Self {
            req_stream: req_client,
            res_stream: res_client,
            recv_buf: Vec::new(),
        }
    }

    fn encode(payload: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{}", payload.len(), payload)
    }

    fn try_decode_one(buf: &mut Vec<u8>) -> Option<String> {
        let header_end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
        let header = std::str::from_utf8(&buf[..header_end]).unwrap();
        let len: usize = header
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse()
            .unwrap();
        let body_start = header_end + 4;
        let body_end = body_start + len;
        if buf.len() < body_end {
            return None;
        }
        let body = String::from_utf8(buf[body_start..body_end].to_vec()).unwrap();
        buf.drain(..body_end);
        Some(body)
    }

    async fn send_request(&mut self, req: Request) {
        let req = serde_json::to_string(&req).unwrap();
        let req = Self::encode(&req);
        self.req_stream.write_all(req.as_bytes()).await.unwrap();
    }

    async fn send_ack(&mut self, id: &Id) {
        let req = Response::from_ok(id.clone(), None::<serde_json::Value>.into());
        let req = serde_json::to_string(&req).unwrap();
        let req = Self::encode(&req);
        self.req_stream.write_all(req.as_bytes()).await.unwrap();
    }

    async fn recv_message(&mut self) -> String {
        loop {
            if let Some(msg) = Self::try_decode_one(&mut self.recv_buf) {
                return msg;
            }
            let mut tmp = [0u8; 4096];
            let n = self.res_stream.read(&mut tmp).await.unwrap();
            assert!(n > 0, "LSP stream closed unexpectedly");
            self.recv_buf.extend_from_slice(&tmp[..n]);
        }
    }

    async fn recv_response(&mut self) -> Response {
        let res = self.recv_message().await;
        serde_json::from_str(&res).unwrap()
    }

    async fn recv_notification(&mut self) -> Request {
        let res = self.recv_message().await;
        serde_json::from_str(&res).unwrap()
    }

    /// Receives until a response arrives, acknowledging interleaved progress requests.
    async fn recv_response_skipping(&mut self) -> Value {
        loop {
            let msg = self.recv_message().await;
            let value: Value = serde_json::from_str(&msg).unwrap();
            if value.get("result").is_some() {
                return value;
            }
            if value["method"] == "window/workDoneProgress/create" {
                let request: Request = serde_json::from_str(&msg).unwrap();
                self.send_ack(request.id().unwrap()).await;
            }
        }
    }
}

fn build_initialize(id: i64) -> Request {
    let mut params = InitializeParams::default();
    params.capabilities.window = Some(WindowClientCapabilities {
        work_done_progress: Some(true),
        ..Default::default()
    });
    Request::build("initialize")
        .params(json!(params))
        .id(id)
        .finish()
}

fn build_initialized() -> Request {
    let params = InitializedParams {};
    Request::build("initialized").params(json!(params)).finish()
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn semantic_tokens_keep_local_styles_on_shorthand_connections() {
    let project = tempfile::tempdir().unwrap();
    let root = editor_project_root(&project);
    std::fs::write(
        root.join("Veryl.toml"),
        "[project]\nname = \"connection_tokens\"\nversion = \"0.1.0\"\n[build]\nexclude_std = true\n",
    )
    .unwrap();
    let file = root.join("top.veryl");
    let source = "module Child #(param WIDTH: u32 = 8, param LANES: u32 = 1) (clk: input clock, enable: input logic) {}
module Top #(param WIDTH: u32 = 8) (clk: input clock) {
    let enabled: logic = 1;
    /* 🦀 */ inst child: Child #(WIDTH, LANES: WIDTH) (clk, enable: enabled);
}
";
    std::fs::write(&file, source).unwrap();
    let uri = Url::from_file_path(file).unwrap();
    let mut server = TestServer::new(Backend::new);
    server
        .send_request(
            Request::build("initialize")
                .params(json!({"capabilities": {"workspace": {"semanticTokens": {"refreshSupport": true}}}}))
                .id(1)
                .finish(),
        )
        .await;
    let initialize = server.recv_response_skipping().await;
    let legend = &initialize["result"]["capabilities"]["semanticTokensProvider"]["legend"];
    let token_types = legend["tokenTypes"].as_array().unwrap();
    let readonly = 1
        << legend["tokenModifiers"]
            .as_array()
            .unwrap()
            .iter()
            .position(|modifier| modifier == "readonly")
            .unwrap();
    server.send_request(build_initialized()).await;
    server
        .send_request(
            Request::build("textDocument/didOpen")
                .params(json!({"textDocument": {
                    "uri": uri, "languageId": "veryl", "version": 1, "text": source,
                }}))
                .finish(),
        )
        .await;
    wait_for_refresh(&mut server).await;
    server
        .send_request(
            Request::build("textDocument/semanticTokens/full")
                .params(json!({"textDocument": {"uri": uri}}))
                .id(2)
                .finish(),
        )
        .await;
    let response = server.recv_response_skipping().await;
    let tokens: SemanticTokens = serde_json::from_value(response["result"].clone()).unwrap();
    let instantiation: Vec<_> = source.lines().nth(3).unwrap().encode_utf16().collect();
    let mut line = 0;
    let mut start = 0;
    let mut actual = Vec::new();
    for token in tokens.data {
        line += token.delta_line;
        start = if token.delta_line == 0 {
            start + token.delta_start
        } else {
            token.delta_start
        };
        if line == 3 {
            let name =
                String::from_utf16(&instantiation[start as usize..(start + token.length) as usize])
                    .unwrap();
            let kind = token_types[token.token_type as usize].as_str().unwrap();
            actual.push((name, kind, token.token_modifiers_bitset));
        }
    }
    assert_eq!(
        actual,
        [
            ("Child", "type", 0),
            ("WIDTH", "variable", readonly),
            ("LANES", "parameter", 0),
            ("WIDTH", "variable", readonly),
            ("clk", "property", 0),
            ("enable", "parameter", 0),
            ("enabled", "variable", 0),
        ]
        .map(|(name, kind, modifiers)| (name.to_owned(), kind, modifiers))
    );
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn semantic_tokens_refresh_after_editing_a_declaration_file() {
    check_semantic_tokens_after_declaration_edit(
        "package Types { const WIDTH: u32 = 8; }",
        "package Types {}",
        "module Top {
    import Types::WIDTH;
    let _qualified: u32 = Types::WIDTH;
    let _imported: u32 = WIDTH;
}",
        &[1, 2, 3],
        (Position::new(3, 26), 0),
        Some("module Disk { let _n: u32 = Types::WIDTH; }"),
    )
    .await;
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn semantic_tokens_refresh_after_editing_a_generic_declaration_file() {
    check_semantic_tokens_after_declaration_edit(
        "package Types::<N: u32> { const WIDTH: u32 = N; }",
        "package Other {}",
        "module Top {
    let _qualified: u32 = Types::<8>::WIDTH;
}",
        &[1],
        (Position::new(1, 40), 0),
        None,
    )
    .await;
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn project_references_follow_transitive_imports_after_editing() {
    check_semantic_tokens_after_declaration_edit(
        "package Target { const WIDTH: u32 = 32; }
package Actual { const WIDTH: u32 = 8; }
package Group { alias package Target = Actual; }",
        "package Target { const WIDTH: u32 = 32; }
package Actual {}
package Group { alias package Target = Actual; }",
        "module Top {
    import Bridge::Selected::*;
    let _qualified: u32 = Bridge::Selected::WIDTH;
    let _imported: u32 = WIDTH;
}",
        &[2, 3],
        (Position::new(3, 26), 1),
        Some(
            "package Bridge {
    import Group::Target;
    alias package Selected = Target;
    const USE: u32 = Selected::WIDTH;
}",
        ),
    )
    .await;
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn watched_sources_update_references_without_reloading_the_project() {
    let project = tempfile::tempdir().unwrap();
    let root = editor_project_root(&project);
    std::fs::write(
        root.join("Veryl.toml"),
        "[project]\nname = \"watched_test\"\nversion = \"0.1.0\"\n[build]\nexclude_std = true\nincremental = false\n",
    )
    .unwrap();
    let definitions = root.join("definitions.veryl");
    let definitions_uri = Url::from_file_path(&definitions).unwrap();
    let references = "module Top { let _value: u32 = Types::WIDTH; }";
    let references_file = root.join("references.veryl");
    std::fs::write(&references_file, references).unwrap();
    std::fs::write(root.join("unrelated.veryl"), "module Unrelated {}").unwrap();
    let references_uri = Url::from_file_path(references_file).unwrap();
    let provider = "package Types { const WIDTH: u32 = 8; }";

    let mut server = TestServer::new(Backend::new);
    server
        .send_request(
            Request::build("initialize")
                .params(json!({"capabilities": {"workspace": {
                    "semanticTokens": {"refreshSupport": true},
                    "didChangeWatchedFiles": {"dynamicRegistration": true}
                }}}))
                .id(1)
                .finish(),
        )
        .await;
    let initialize = server.recv_response_skipping().await;
    let variable =
        initialize["result"]["capabilities"]["semanticTokensProvider"]["legend"]["tokenTypes"]
            .as_array()
            .unwrap()
            .iter()
            .position(|token| token == "variable")
            .unwrap() as u32;
    server.send_request(build_initialized()).await;
    loop {
        let request = server.recv_notification().await;
        if request.method() == "client/registerCapability" {
            let registration = &request.params().unwrap()["registrations"][0];
            assert_eq!(registration["method"], "workspace/didChangeWatchedFiles");
            assert_eq!(
                registration["registerOptions"]["watchers"][0]["globPattern"],
                "**/*.veryl"
            );
            server.send_ack(request.id().unwrap()).await;
            break;
        }
    }

    for (uri, text) in [(&references_uri, references), (&definitions_uri, provider)] {
        server
            .send_request(
                Request::build("textDocument/didOpen")
                    .params(json!({"textDocument": {"uri": uri, "languageId": "veryl", "version": 1, "text": text}}))
                    .finish(),
            )
            .await;
        let analyzed = wait_for_refresh(&mut server).await;
        if uri == &references_uri {
            assert_eq!(analyzed, 1);
            assert!(
                semantic_lines(&mut server, &references_uri, references, variable)
                    .await
                    .is_empty()
            );
        } else {
            assert_eq!(analyzed, 0);
            assert_eq!(
                semantic_lines(&mut server, &references_uri, references, variable).await,
                [0]
            );
        }
    }

    // Saving externally while the editor is open leaves its buffer authoritative.
    std::fs::write(&definitions, "package Types {}").unwrap();
    let watched = |typ| {
        Request::build("workspace/didChangeWatchedFiles")
            .params(json!({"changes": [{"uri": definitions_uri, "type": typ}]}))
            .finish()
    };
    server.send_request(watched(FileChangeType::CREATED)).await;
    assert_eq!(
        semantic_lines(&mut server, &references_uri, references, variable).await,
        [0]
    );
    server
        .send_request(
            Request::build("textDocument/didClose")
                .params(json!({"textDocument": {"uri": definitions_uri}}))
                .finish(),
        )
        .await;
    assert_eq!(wait_for_refresh(&mut server).await, 0);
    assert!(
        semantic_lines(&mut server, &references_uri, references, variable)
            .await
            .is_empty()
    );

    for (typ, contents, highlighted) in [
        (FileChangeType::CHANGED, Some(provider), true),
        (FileChangeType::CHANGED, Some("package"), false),
        (FileChangeType::CHANGED, Some(provider), true),
        (FileChangeType::DELETED, None, false),
        (FileChangeType::CREATED, Some(provider), true),
        (FileChangeType::DELETED, None, false),
    ] {
        if let Some(contents) = contents {
            std::fs::write(&definitions, contents).unwrap();
        } else {
            std::fs::remove_file(&definitions).unwrap();
        }
        server.send_request(watched(typ)).await;
        assert_eq!(wait_for_refresh(&mut server).await, 0);
        assert_eq!(
            !semantic_lines(&mut server, &references_uri, references, variable)
                .await
                .is_empty(),
            highlighted,
        );
    }

    let old_path = root.join("renamed-from.veryl");
    let old_uri = Url::from_file_path(&old_path).unwrap();
    std::fs::write(&old_path, provider).unwrap();
    server
        .send_request(
            Request::build("workspace/didChangeWatchedFiles")
                .params(json!({"changes": [{"uri": old_uri, "type": FileChangeType::CREATED}]}))
                .finish(),
        )
        .await;
    assert_eq!(wait_for_refresh(&mut server).await, 0);

    std::fs::rename(&old_path, &definitions).unwrap();
    server
        .send_request(
            Request::build("workspace/didRenameFiles")
                .params(json!({"files": [{"oldUri": old_uri, "newUri": definitions_uri}]}))
                .finish(),
        )
        .await;
    assert_eq!(wait_for_refresh(&mut server).await, 0);
    assert_eq!(
        semantic_lines(&mut server, &references_uri, references, variable).await,
        [0]
    );
    server
        .send_request(
            Request::build("textDocument/definition")
                .params(json!({
                    "textDocument": {"uri": references_uri},
                    "position": {"line": 0, "character": references.find("WIDTH").unwrap()},
                }))
                .id(2)
                .finish(),
        )
        .await;
    let response = server.recv_response_skipping().await;
    assert_eq!(response["result"]["uri"], json!(definitions_uri));
}

async fn wait_for_refresh(server: &mut TestServer) -> usize {
    let mut files_analyzed = 0;
    loop {
        let request = server.recv_notification().await;
        if request.method() == "workspace/semanticTokens/refresh" {
            server.send_ack(request.id().unwrap()).await;
            return files_analyzed;
        }
        if request.method() == "window/logMessage"
            && request
                .params()
                .and_then(|params| params["message"].as_str())
                .is_some_and(|message| message.starts_with("background_analyze: "))
        {
            files_analyzed += 1;
        }
    }
}

async fn semantic_lines(
    server: &mut TestServer,
    uri: &Url,
    references: &str,
    variable: u32,
) -> Vec<u32> {
    server
        .send_request(
            Request::build("textDocument/semanticTokens/full")
                .params(json!({"textDocument": {"uri": uri}}))
                .id(22)
                .finish(),
        )
        .await;
    let response = server.recv_response_skipping().await;
    let tokens: SemanticTokens = serde_json::from_value(response["result"].clone()).unwrap();
    let mut line = 0;
    let mut column = 0;
    let mut highlighted = Vec::new();
    let lines: Vec<_> = references.lines().collect();
    for token in tokens.data {
        line += token.delta_line;
        column = if token.delta_line == 0 {
            column + token.delta_start
        } else {
            token.delta_start
        };
        let source = lines[line as usize];
        let text = &source[column as usize..(column + token.length) as usize];
        if token.token_type == variable && text == "WIDTH" {
            highlighted.push(line);
        }
    }
    highlighted
}

async fn check_semantic_tokens_after_declaration_edit(
    definitions: &str,
    without_width: &str,
    references: &str,
    expected_lines: &[u32],
    navigation: (Position, u32),
    disk_source: Option<&str>,
) {
    let project = tempfile::tempdir().unwrap();
    let root = editor_project_root(&project);
    std::fs::write(
        root.join("Veryl.toml"),
        "[project]\nname = \"highlight_test\"\nversion = \"0.1.0\"\n[build]\nexclude_std = true\nincremental = false\n",
    )
    .unwrap();
    let definitions_file = root.join("definitions.veryl");
    let references_file = root.join("references.veryl");
    std::fs::write(&definitions_file, definitions).unwrap();
    std::fs::write(&references_file, references).unwrap();
    let definitions_uri = Url::from_file_path(definitions_file).unwrap();
    let references_uri = Url::from_file_path(references_file).unwrap();
    let disk_uri = if let Some(disk_source) = disk_source {
        let file = root.join("disk.veryl");
        std::fs::write(&file, disk_source).unwrap();
        Some(Url::from_file_path(file).unwrap())
    } else {
        None
    };

    let mut server = TestServer::new(Backend::new);
    server
        .send_request(
            Request::build("initialize")
                .params(json!({"capabilities": {"workspace": {"semanticTokens": {"refreshSupport": true}}}}))
                .id(1)
                .finish(),
        )
        .await;
    let initialize = server.recv_response_skipping().await;
    let variable =
        initialize["result"]["capabilities"]["semanticTokensProvider"]["legend"]["tokenTypes"]
            .as_array()
            .unwrap()
            .iter()
            .position(|x| x == "variable")
            .unwrap() as u32;
    server.send_request(build_initialized()).await;

    let edited_definitions = format!("{definitions}\n\n");
    let edited_references = format!("{references}\n");
    let updates = [
        (&references_uri, 1, references, expected_lines),
        (&definitions_uri, 1, definitions, expected_lines),
        (
            &definitions_uri,
            2,
            edited_definitions.as_str(),
            expected_lines,
        ),
        (&definitions_uri, 3, without_width, &[]),
        (&definitions_uri, 4, "package", &[]),
        (&definitions_uri, 5, definitions, expected_lines),
        (
            &references_uri,
            2,
            edited_references.as_str(),
            expected_lines,
        ),
    ];
    for (step, (uri, version, text, expected_lines)) in updates.into_iter().enumerate() {
        let method = if version == 1 {
            "textDocument/didOpen"
        } else {
            "textDocument/didChange"
        };
        let params = if method == "textDocument/didOpen" {
            json!({"textDocument": {"uri": uri, "languageId": "veryl", "version": version, "text": text}})
        } else {
            json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]})
        };
        server
            .send_request(Request::build(method).params(params).finish())
            .await;
        let files_analyzed = wait_for_refresh(&mut server).await;
        if step == 0 {
            assert!(files_analyzed > 0, "the first open should load the project");
        } else {
            assert_eq!(files_analyzed, 0, "the loaded project should be reused");
        }
        if step % 2 == 1 {
            assert_eq!(
                semantic_lines(&mut server, &references_uri, references, variable).await,
                expected_lines
            );
        }

        let (position, definition_line) = navigation;
        let params = json!({
            "textDocument": {"uri": references_uri},
            "position": position,
            "context": {"includeDeclaration": false},
        });
        server
            .send_request(
                Request::build("textDocument/definition")
                    .params(params.clone())
                    .id(20)
                    .finish(),
            )
            .await;
        let response = server.recv_response_skipping().await;
        let definition: Option<Location> =
            serde_json::from_value(response["result"].clone()).unwrap();
        assert_eq!(
            definition
                .as_ref()
                .map(|location| (&location.uri, location.range.start.line)),
            (!expected_lines.is_empty()).then_some((&definitions_uri, definition_line)),
        );
        server
            .send_request(
                Request::build("textDocument/references")
                    .params(params)
                    .id(21)
                    .finish(),
            )
            .await;
        let response = server.recv_response_skipping().await;
        let locations: Vec<Location> = serde_json::from_value(response["result"].clone()).unwrap();
        let mut open_lines: Vec<_> = locations
            .iter()
            .filter(|location| location.uri == references_uri)
            .map(|location| location.range.start.line)
            .collect();
        open_lines.sort_unstable();
        assert_eq!(open_lines, expected_lines);
        if let Some(disk_uri) = &disk_uri {
            assert_eq!(
                locations.iter().any(|location| location.uri == *disk_uri),
                !expected_lines.is_empty()
            );
        }
        if step % 2 == 0 {
            assert_eq!(
                semantic_lines(&mut server, &references_uri, references, variable).await,
                expected_lines
            );
        }
    }
}

fn editor_project_root(project: &tempfile::TempDir) -> PathBuf {
    #[cfg(unix)]
    {
        let real = project.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = project.path().join("editor");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        alias
    }
    #[cfg(not(unix))]
    project.path().to_path_buf()
}

fn build_did_open(text: &str) -> Request {
    let mut path = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    path.pop();
    path.pop();
    path.push("test.veryl");
    build_did_open_at(Url::from_file_path(path).unwrap(), text)
}

fn build_did_open_at(uri: Url, text: &str) -> Request {
    let text_document = TextDocumentItem {
        uri,
        language_id: "veryl".to_string(),
        version: 0,
        text: text.to_string(),
    };

    let params = DidOpenTextDocumentParams { text_document };

    Request::build("textDocument/didOpen")
        .params(json!(params))
        .finish()
}

fn editor_project() -> (tempfile::TempDir, Url) {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("Veryl.toml"),
        "[project]\nname = \"completion_test\"\nversion = \"0.1.0\"\n[build]\nexclude_std = true\nincremental = false\n",
    )
    .unwrap();
    let uri = Url::from_file_path(project.path().join("test.veryl")).unwrap();
    (project, uri)
}

fn build_completion(
    uri: Url,
    id: i64,
    line: u32,
    character: u32,
    context: CompletionContext,
) -> Request {
    let params = CompletionParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position: Position { line, character },
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: Some(context),
    };

    Request::build("textDocument/completion")
        .params(json!(params))
        .id(id)
        .finish()
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn completion_tb_component_method() {
    let (_project, uri) = editor_project();
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let res = server.recv_response().await;
    assert!(res.is_ok());

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");

    // `clk.` and `next();` are split across lines so the line under the
    // cursor ends with the member access under completion while the whole
    // document still parses.
    let code = "#[test(t)]\nmodule t {\n    inst clk: $tb::clock_gen;\n    initial {\n        clk.\n        next();\n    }\n}\n";
    let req = build_did_open_at(uri.clone(), code);
    server.send_request(req).await;

    // Cursor right after `clk.` (0-based position).
    let req = build_completion(
        uri,
        2,
        4,
        12,
        CompletionContext {
            trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
            trigger_character: Some(".".to_string()),
        },
    );
    server.send_request(req).await;

    let res = server.recv_response_skipping().await;
    let items = res["result"].as_array().unwrap();
    assert!(
        items.iter().any(|x| x["label"] == "next"),
        "expected `next` in completion items, got: {items:?}",
    );
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn completion_in_unparsable_document() {
    let (_project, uri) = editor_project();
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let res = server.recv_response().await;
    assert!(res.is_ok());

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");

    // The only open source does not parse, so nothing of the project has been analyzed.
    let code = "module t {\n    let a: logic = mo\n}\n";
    let req = build_did_open_at(uri.clone(), code);
    server.send_request(req).await;

    let context = CompletionContext {
        trigger_kind: CompletionTriggerKind::INVOKED,
        trigger_character: None,
    };
    let req = build_completion(uri, 2, 1, 21, context);
    server.send_request(req).await;

    let res = server.recv_response_skipping().await;
    let items = res["result"].as_array().unwrap();
    assert!(
        items.iter().any(|x| x["label"] == "module"),
        "expected keyword items, got: {items:?}",
    );
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn completion_keeps_local_signals_while_typing() {
    let (_project, uri) = editor_project();
    let mut server = TestServer::new(Backend::new);
    server.send_request(build_initialize(1)).await;
    assert!(server.recv_response().await.is_ok());
    server.send_request(build_initialized()).await;
    assert_eq!(
        server.recv_notification().await.method(),
        "window/logMessage"
    );

    let code = concat!(
        "module counter (count_enable: input logic) {\n",
        "    var count_value: logic;\n",
        "    function read () -> logic {\n",
        "        return count_value;\n",
        "    }\n",
        "}\n",
        "module other { var count_unrelated: logic; }\n",
    );
    server
        .send_request(build_did_open_at(uri.clone(), code))
        .await;

    let typed_line = "        return count_";
    let broken = code.replace("        return count_value;", &format!("\n{typed_line}"));
    let renamed = broken.replace("var count_value:", "var count_output:");
    for (step, (text, line, expected)) in [
        (code, 3, &["count_enable", "count_value"][..]),
        (&broken, 4, &["count_enable", "count_value"][..]),
        (&renamed, 4, &["count_enable"][..]),
    ]
    .into_iter()
    .enumerate()
    {
        if step > 0 {
            let params = json!({
                "textDocument": {"uri": uri, "version": step},
                "contentChanges": [{"text": text}]
            });
            server
                .send_request(
                    Request::build("textDocument/didChange")
                        .params(params)
                        .finish(),
                )
                .await;
        }
        let params = json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": typed_line.len()},
        });
        server
            .send_request(
                Request::build("textDocument/completion")
                    .params(params)
                    .id(step as i64 + 2)
                    .finish(),
            )
            .await;

        let response = server.recv_response_skipping().await;
        let items = response["result"].as_array().unwrap();
        let mut matches = items
            .iter()
            .filter(|item| item["label"].as_str().unwrap().starts_with("count_"))
            .collect::<Vec<_>>();
        matches.sort_by_key(|item| item["label"].as_str().unwrap());
        assert_eq!(
            matches
                .iter()
                .map(|item| item["label"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected,
        );
        for item in matches {
            assert_eq!(item["textEdit"]["newText"], item["label"]);
            assert_eq!(
                item["textEdit"]["range"],
                json!({
                    "start": {"line": line, "character": "        return ".len()},
                    "end": {"line": line, "character": typed_line.len()},
                })
            );
        }
    }
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn completion_keeps_function_locals_in_incomplete_returns() {
    let (_project, uri) = editor_project();
    let source = "module Example (my_input: input logic) {
    function my_func () -> logic {
        let local_data: logic = my_input;
        if my_input {
            let local_inner: logic = local_data;
            return local_inner;
        }
        return local_data;
    }
    function other () -> logic {
        let local_other: logic = my_input;
        return local_other;
    }
}";
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;
    wait_for_refresh(&mut server).await;

    for (step, (suffix, expected)) in [
        ("_data;", vec!["local_data"]),
        ("_inner;", vec!["local_data", "local_inner"]),
    ]
    .into_iter()
    .enumerate()
    {
        let needle = format!("return local{suffix}");
        let cursor = find_utf16_position(source, &needle, 0);
        let cursor = Position::new(cursor.line, cursor.character + "return local".len() as u32);
        let broken = source.replace(&needle, "return local");
        server
            .send_request(
                Request::build("textDocument/didChange")
                    .params(json!({"textDocument": {"uri": uri, "version": step+1},
                "contentChanges": [{"text": broken}]}))
                    .finish(),
            )
            .await;
        let response = lsp_request(&mut server, step as i64 + 2, "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": cursor, "context": {"triggerKind": 1}})).await;
        let mut locals: Vec<_> = response
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str())
            .filter(|name| name.starts_with("local_"))
            .collect();
        locals.sort_unstable();
        assert_eq!(locals, expected);
    }
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn did_open() {
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let res = server.recv_response().await;
    assert!(res.is_ok());

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");
    assert_eq!(res.params().unwrap()["message"], "server initialized!");

    let req = build_did_open("module A {}");
    server.send_request(req).await;

    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");
    assert_eq!(res.params().unwrap()["message"], "did_open");

    let res = server.recv_notification().await;
    dbg!(&res);
    assert_eq!(res.method(), "textDocument/publishDiagnostics");
    assert!(
        res.params().unwrap()["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn diagnostics() {
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let res = server.recv_response().await;
    assert!(res.is_ok());

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");
    assert_eq!(res.params().unwrap()["message"], "server initialized!");

    let req = build_did_open("module A  var a: logic; }");
    server.send_request(req).await;

    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");
    assert_eq!(res.params().unwrap()["message"], "did_open");

    let res = server.recv_notification().await;
    dbg!(&res);
    assert_eq!(res.method(), "textDocument/publishDiagnostics");
    let diags = res.params().unwrap()["diagnostics"].as_array().unwrap();
    assert_eq!(diags[0]["code"], Value::from("ParserError::SyntaxError"));
    assert_eq!(diags[0]["range"]["start"]["character"], Value::from(10));
    assert_eq!(diags[0]["range"]["start"]["line"], Value::from(0));
    assert_eq!(diags[0]["range"]["end"]["character"], Value::from(13));
    assert_eq!(diags[0]["range"]["end"]["line"], Value::from(0));
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn combinational_loop_diagnostic() {
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let _ = server.recv_response().await;

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");

    let code = "module Top (\n    a: input  logic<8>,\n    b: output logic<8>,\n    c: output logic<8>,\n) {\n    assign b = c + a;\n    assign c = b + 1;\n}\n";
    let req = build_did_open(code);
    server.send_request(req).await;

    // did_open log
    let _ = server.recv_notification().await;

    // diagnostics
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "textDocument/publishDiagnostics");
    let diags = res.params().unwrap()["diagnostics"].as_array().unwrap();
    assert!(!diags.is_empty(), "expected combinational_loop diagnostic");
    let diag = &diags[0];
    assert_eq!(diag["code"], Value::from("combinational_loop"));
    assert_eq!(
        diag["message"],
        Value::from("Semantic Error: combinational loop detected: b -> c -> b"),
    );
    let related = diag["relatedInformation"].as_array();
    assert!(
        related.is_some_and(|r| !r.is_empty()),
        "expected non-empty relatedInformation, got: {diag}",
    );
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn instantiation_note_diagnostic() {
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let _ = server.recv_response().await;

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");

    let code = "module Leaf #(param W: u32 = 1) (i: input logic<8>, o: output logic) {\n    assign o = i[W + 5];\n}\nmodule Top (i: input logic<8>, o: output logic) {\n    inst l: Leaf #(W: 9) (i, o);\n}\n";
    let req = build_did_open(code);
    server.send_request(req).await;

    // did_open log
    let _ = server.recv_notification().await;

    // diagnostics
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "textDocument/publishDiagnostics");
    let diags = res.params().unwrap()["diagnostics"].as_array().unwrap();
    let diag = diags
        .iter()
        .find(|x| x["code"] == "invalid_select")
        .unwrap_or_else(|| panic!("expected invalid_select, got: {diags:?}"));
    let related = diag["relatedInformation"].as_array().unwrap();
    assert_eq!(related.len(), 1, "{diag}");
    assert_eq!(
        related[0]["message"],
        Value::from("reported inside l: Leaf #(W: 9)")
    );
    assert_eq!(
        related[0]["location"]["range"]["start"]["line"],
        Value::from(4)
    );
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn progress() {
    let mut server = TestServer::new(Backend::new);

    let req = build_initialize(1);
    server.send_request(req).await;
    let res = server.recv_response().await;
    assert!(res.is_ok());

    let req = build_initialized();
    server.send_request(req).await;
    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");
    assert_eq!(res.params().unwrap()["message"], "server initialized!");

    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("Veryl.toml"),
        "[project]\nname=\"progress_test\"\nversion=\"0.1.0\"\n[build]\nexclude_std=true\n",
    )
    .unwrap();
    std::fs::write(project.path().join("child.veryl"), "module Child {}").unwrap();
    let uri = Url::from_file_path(project.path().join("test.veryl")).unwrap();
    let req = Request::build("textDocument/didOpen").params(json!({"textDocument":{"uri":uri,"languageId":"veryl","version":0,"text":"module A {}"}})).finish();
    server.send_request(req).await;

    let res = server.recv_notification().await;
    assert_eq!(res.method(), "window/logMessage");
    assert_eq!(res.params().unwrap()["message"], "did_open");

    let res = server.recv_notification().await;
    dbg!(&res);
    assert_eq!(res.method(), "textDocument/publishDiagnostics");

    let mut res = server.recv_notification().await;
    while res.method() == "textDocument/publishDiagnostics" {
        res = server.recv_notification().await;
    }
    assert_eq!(res.method(), "window/workDoneProgress/create");

    server.send_ack(res.id().unwrap()).await;

    let mut progress_finish = false;
    let mut percentage = 0;
    while !progress_finish {
        let res = server.recv_notification().await;
        dbg!(&res);
        if res.method() == "$/progress" {
            if res.params().unwrap()["value"]["kind"] == "end" {
                progress_finish = true;
            } else if res.params().unwrap()["value"]["kind"] == "report" {
                percentage = res.params().unwrap()["value"]["percentage"]
                    .as_i64()
                    .unwrap();
            }
        }
    }
    assert_eq!(percentage, 100);
}

fn find_utf16_position(source: &str, needle: &str, occurrence: usize) -> Position {
    let mut search_from = 0;
    let mut offset = None;
    for _ in 0..=occurrence {
        let rel = source[search_from..].find(needle).unwrap();
        let pos = search_from + rel;
        offset = Some(pos);
        search_from = pos + needle.len();
    }
    let offset = offset.unwrap();
    let line = source[..offset].bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = source[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let character = source[line_start..offset]
        .chars()
        .map(char::len_utf16)
        .sum::<usize>() as u32;
    Position { line, character }
}

async fn request_hover(
    server: &mut TestServer,
    uri: &Url,
    id: i64,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<Hover> {
    let pos = find_utf16_position(source, needle, occurrence);
    let params = HoverParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: pos,
        },
        work_done_progress_params: Default::default(),
    };
    server
        .send_request(
            Request::build("textDocument/hover")
                .params(json!(params))
                .id(id)
                .finish(),
        )
        .await;
    let response = server.recv_response_skipping().await;
    serde_json::from_value(response["result"].clone()).unwrap()
}

fn hover_markdown(hover: &Hover) -> &str {
    match &hover.contents {
        HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }) => value,
        other => panic!("expected markdown hover, got {other:?}"),
    }
}

async fn request_definition(
    server: &mut TestServer,
    uri: &Url,
    id: i64,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Option<Location> {
    let pos = find_utf16_position(source, needle, occurrence);
    let params = GotoDefinitionParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: pos,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    server
        .send_request(
            Request::build("textDocument/definition")
                .params(json!(params))
                .id(id)
                .finish(),
        )
        .await;
    let response = server.recv_response_skipping().await;
    serde_json::from_value(response["result"].clone()).unwrap()
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn hover_renders_markdown_evaluated_info_and_contextual_targets() {
    let project = tempfile::tempdir().unwrap();
    let root = editor_project_root(&project);
    std::fs::write(
        root.join("Veryl.toml"),
        "[project]\nname = \"hover_test\"\nversion = \"0.1.0\"\n[build]\nexclude_std = true\nincremental = false\n",
    )
    .unwrap();

    let source = r#"pub package Types {
    /// Machine word alias.
    type Word = logic<32>;
    enum State: logic<2> {
        Idle,
        Run = 2,
        Done,
    }
    /// Packet header and state.
    struct Packet {
        state: State,
        payload: Word,
    }
    const MASK: logic<8> = 8'hff;
}
interface Bus {
    var valid: logic;
    var data: Types::Word;
    modport master {
        valid: output,
        data: output,
    }
}
module Child #(
    param WIDTH: u32 = 16,
    param LANES: u32 = 4,
) (
    /// Child clock input.
    clk: input clock,
    /// Child enable input.
    enable: input logic,
    valid: output logic,
) {
    assign valid = enable;
}
module Top #(
    param WIDTH: u32 = 32,
) (
    /// Top system clock.
    clk: input clock,
    bus: modport Bus::master,
) {
    let enabled: logic = 1;
    let inferred = Types::MASK;
    var arr: Types::Word [4];
    var v: logic;
    /* 🦀 */ inst u_child: Child #(WIDTH, LANES: WIDTH) (clk, enable: enabled, valid: v);
    let _s: Types::State = Types::State::Run;
    let _p: Types::Packet = Types::Packet'{ state: Types::State::Idle, payload: 0 };
    let _f: Types::State = _p.state;
    assign arr = '{default: 0};
    assign bus.valid = v;
    assign bus.data = arr[0];
}
"#;

    let file = root.join("hover.veryl");
    std::fs::write(&file, source).unwrap();
    let uri = Url::from_file_path(&file).unwrap();

    let mut server = TestServer::new(Backend::new);
    server.send_request(build_initialize(1)).await;
    let res = server.recv_response().await;
    assert!(res.is_ok());
    server.send_request(build_initialized()).await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;

    loop {
        let note = server.recv_notification().await;
        if note.method() == "textDocument/publishDiagnostics" {
            let diags = note.params().unwrap()["diagnostics"].as_array().unwrap();
            assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
            break;
        }
    }

    let mut next_id = 10;
    let mut id = || {
        next_id += 1;
        next_id
    };

    // Path prefix truncation: Types::State::Run -> Types, State, Run.
    let h_pkg = request_hover(&mut server, &uri, id(), source, "Types::State::Run", 0)
        .await
        .unwrap();
    assert!(
        hover_markdown(&h_pkg).contains("package Types"),
        "{}",
        hover_markdown(&h_pkg)
    );

    let h_enum = request_hover(&mut server, &uri, id(), source, "State::Run", 0)
        .await
        .unwrap();
    let md_enum = hover_markdown(&h_enum);
    assert!(md_enum.contains("enum State: logic<2>"), "{md_enum}");
    assert!(md_enum.contains("Width: `2 bits`"), "{md_enum}");

    let h_member = request_hover(&mut server, &uri, id(), source, "Run;", 0)
        .await
        .unwrap();
    let md_member = hover_markdown(&h_member);
    assert!(md_member.contains("Run = 2"), "{md_member}");
    assert!(md_member.contains("Value: `2`"), "{md_member}");
    assert!(
        md_member.contains("in `hover_test::Types::State`"),
        "{md_member}"
    );

    // Constant value (dec + hex) and typedef target.
    let h_const = request_hover(&mut server, &uri, id(), source, "Types::MASK;", 0).await;
    assert!(h_const.is_some());
    let h_mask = request_hover(&mut server, &uri, id(), source, "MASK;", 0)
        .await
        .unwrap();
    let md_mask = hover_markdown(&h_mask);
    assert!(
        md_mask.contains("const MASK: logic<8> = 8'hff"),
        "{md_mask}"
    );
    assert!(md_mask.contains("Width: `8 bits`"), "{md_mask}");
    assert!(md_mask.contains("Value: `255 (0xff)`"), "{md_mask}");

    // Typedef Word.
    let h_word = request_hover(&mut server, &uri, id(), source, "Word [4];", 0)
        .await
        .unwrap();
    let md_word = hover_markdown(&h_word);
    assert!(md_word.contains("type Word = logic<32>"), "{md_word}");
    assert!(md_word.contains("Machine word alias."), "{md_word}");

    // Inferred `let` type from IR / resolved_type_table.
    let h_inferred = request_hover(&mut server, &uri, id(), source, "inferred =", 0)
        .await
        .unwrap();
    let md_inferred = hover_markdown(&h_inferred);
    assert!(
        md_inferred.contains("let inferred: logic<8>"),
        "{md_inferred}"
    );
    assert!(md_inferred.contains("Width: `8 bits`"), "{md_inferred}");

    // Array variable with typedef element type.
    let h_arr = request_hover(&mut server, &uri, id(), source, "arr: Types::Word", 0)
        .await
        .unwrap();
    let md_arr = hover_markdown(&h_arr);
    assert!(md_arr.contains("var arr: Types::Word [4]"), "{md_arr}");
    assert!(
        md_arr.contains("Width: `32 bits per element (128 bits total)`"),
        "{md_arr}"
    );

    // Struct constructor field and dotted member access both resolve Packet::state.
    let h_ctor_state = request_hover(&mut server, &uri, id(), source, "state: Types::State", 0)
        .await
        .unwrap();
    let md_ctor_state = hover_markdown(&h_ctor_state);
    assert!(md_ctor_state.contains("state: State"), "{md_ctor_state}");
    assert!(
        md_ctor_state.contains("in `hover_test::Types::Packet`"),
        "{md_ctor_state}"
    );

    let h_dot_state = request_hover(&mut server, &uri, id(), source, "state;", 0)
        .await
        .unwrap();
    assert!(hover_markdown(&h_dot_state).contains("state: State"));

    let def_ctor_state =
        request_definition(&mut server, &uri, id(), source, "state: Types::State", 0)
            .await
            .unwrap();
    assert_eq!(
        def_ctor_state.range.start,
        find_utf16_position(source, "state: State,", 0)
    );

    // Shorthand parameter connection: dual-sided hover.
    let h_sh_param = request_hover(&mut server, &uri, id(), source, "WIDTH, LANES", 0)
        .await
        .unwrap();
    let md_sh_param = hover_markdown(&h_sh_param);
    assert!(
        md_sh_param.contains("**Connected Parameter**"),
        "{md_sh_param}"
    );
    assert!(
        md_sh_param.contains("param WIDTH: u32 = 16"),
        "{md_sh_param}"
    );
    assert!(
        md_sh_param.contains("in `hover_test::Child`"),
        "{md_sh_param}"
    );
    assert!(md_sh_param.contains("**Local Argument**"), "{md_sh_param}");
    assert!(
        md_sh_param.contains("param WIDTH: u32 = 32"),
        "{md_sh_param}"
    );
    assert!(
        md_sh_param.contains("in `hover_test::Top`"),
        "{md_sh_param}"
    );

    // Explicit parameter label: callee-only hover and goto-definition.
    let h_ex_param = request_hover(&mut server, &uri, id(), source, "LANES: WIDTH", 0)
        .await
        .unwrap();
    let md_ex_param = hover_markdown(&h_ex_param);
    assert!(
        md_ex_param.contains("param LANES: u32 = 4"),
        "{md_ex_param}"
    );
    assert!(
        md_ex_param.contains("in `hover_test::Child`"),
        "{md_ex_param}"
    );
    assert!(!md_ex_param.contains("Local Argument"), "{md_ex_param}");

    let def_ex_param = request_definition(&mut server, &uri, id(), source, "LANES: WIDTH", 0)
        .await
        .unwrap();
    assert_eq!(
        def_ex_param.range.start,
        find_utf16_position(source, "LANES: u32", 0)
    );

    // Shorthand port connection after astral emoji: dual-sided hover + accurate UTF-16 range.
    let h_sh_port = request_hover(&mut server, &uri, id(), source, "clk, enable:", 0)
        .await
        .unwrap();
    let md_sh_port = hover_markdown(&h_sh_port);
    assert!(md_sh_port.contains("**Connected Port**"), "{md_sh_port}");
    assert!(md_sh_port.contains("Child clock input."), "{md_sh_port}");
    assert!(md_sh_port.contains("**Local Argument**"), "{md_sh_port}");
    assert!(md_sh_port.contains("Top system clock."), "{md_sh_port}");
    let expected_clk_pos = find_utf16_position(source, "clk, enable:", 0);
    let range = h_sh_port.range.unwrap();
    assert_eq!(range.start, expected_clk_pos);
    assert_eq!(range.end.character, expected_clk_pos.character + 3);

    // Explicit port label and explicit argument resolve to different sides.
    let h_ex_port_label = request_hover(&mut server, &uri, id(), source, "enable: enabled", 0)
        .await
        .unwrap();
    let md_ex_port_label = hover_markdown(&h_ex_port_label);
    assert!(
        md_ex_port_label.contains("enable: input logic"),
        "{md_ex_port_label}"
    );
    assert!(
        md_ex_port_label.contains("Child enable input."),
        "{md_ex_port_label}"
    );
    assert!(
        !md_ex_port_label.contains("Local Argument"),
        "{md_ex_port_label}"
    );

    let h_ex_port_arg = request_hover(&mut server, &uri, id(), source, "enabled, valid:", 0)
        .await
        .unwrap();
    let md_ex_port_arg = hover_markdown(&h_ex_port_arg);
    assert!(
        md_ex_port_arg.contains("let enabled: logic"),
        "{md_ex_port_arg}"
    );
    assert!(
        !md_ex_port_arg.contains("Child enable input."),
        "{md_ex_port_arg}"
    );

    // Modport member hover includes direction and underlying type.
    let h_modport_member = request_hover(&mut server, &uri, id(), source, "valid = v;", 0)
        .await
        .unwrap();
    let md_modport_member = hover_markdown(&h_modport_member);
    assert!(
        md_modport_member.contains("valid: output"),
        "{md_modport_member}"
    );
    assert!(
        md_modport_member.contains("Type: `logic`"),
        "{md_modport_member}"
    );

    // Keyword returns no hover cleanly.
    let h_kw = request_hover(&mut server, &uri, id(), source, "pub package Types", 0).await;
    assert!(h_kw.is_none(), "expected None for keyword, got {h_kw:?}");
}

async fn hover_test_server() -> TestServer {
    let mut server = TestServer::new(Backend::new);
    server.send_request(
        Request::build("initialize")
            .params(json!({"capabilities": {"workspace": {"semanticTokens": {"refreshSupport": true}}}}))
            .id(1).finish()
    ).await;
    server.recv_response_skipping().await;
    server.send_request(build_initialized()).await;
    server
}

async fn change_and_wait_for_refresh(server: &mut TestServer, uri: &Url, text: &str) {
    server
        .send_request(
            Request::build("textDocument/didChange")
                .params(json!({
                    "textDocument": {"uri": uri, "version": 1},
                    "contentChanges": [{"text": text}]
                }))
                .finish(),
        )
        .await;
    wait_for_refresh(server).await;
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn hover_survives_indexing_a_second_project_with_a_shared_dependency() {
    let (project, _) = editor_project();
    // Match the canonical paths used when resolving local dependencies.
    let root = project.path().canonicalize().unwrap();
    let uri = Url::from_file_path(root.join("test.veryl")).unwrap();
    let source = "pub package Types { const WIDTH: u32 = 8; }";
    std::fs::write(root.join("test.veryl"), source).unwrap();
    // This unopened file contributes references to the first project's index.
    let sibling = root.join("sibling.veryl");
    std::fs::write(
        &sibling,
        "module Sibling { let _x: logic<Types::WIDTH> = 0; }",
    )
    .unwrap();
    let bench = root.join("bench");
    std::fs::create_dir(&bench).unwrap();
    std::fs::write(
        bench.join("Veryl.toml"),
        r#"[project]
name = "bench"
version = "0.1.0"
[build]
exclude_std = true
incremental = false
[dependencies]
completion_test = { path = ".." }
"#,
    )
    .unwrap();
    let bench_uri = Url::from_file_path(bench.join("bench.veryl")).unwrap();
    let bench_source = "module Bench { let _y: logic<completion_test::Types::WIDTH> = 0; }";
    let mut server = hover_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;
    wait_for_refresh(&mut server).await;
    let first = request_hover(&mut server, &uri, 2, source, "WIDTH", 0)
        .await
        .unwrap();

    server
        .send_request(build_did_open_at(bench_uri.clone(), bench_source))
        .await;
    wait_for_refresh(&mut server).await;
    let other = request_hover(&mut server, &bench_uri, 3, bench_source, "_y", 0)
        .await
        .unwrap();
    assert!(hover_markdown(&other).contains("Width: `8 bits`"));
    let again = request_hover(&mut server, &uri, 4, source, "WIDTH", 0)
        .await
        .unwrap();
    assert_eq!(hover_markdown(&first), hover_markdown(&again));

    let references = lsp_request(
        &mut server,
        5,
        "textDocument/references",
        json!({
            "textDocument": {"uri": uri},
            "position": find_utf16_position(source, "WIDTH", 0),
            "context": {"includeDeclaration": false}
        }),
    )
    .await;
    let sibling_uri = Url::from_file_path(sibling).unwrap();
    assert!(
        references
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["uri"] == json!(sibling_uri))
    );
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn hover_refreshes_dependent_width_after_package_edit() {
    let (project, top) = editor_project();
    let file = project.path().join("types.veryl");
    let package = Url::from_file_path(&file).unwrap();
    let initial = "package Types { const WIDTH: u32 = 8; }";
    std::fs::write(&file, initial).unwrap();
    let source = "module Top {
    let _data: logic<Types::WIDTH> = 0;
    const DOUBLE: u32 = Types::WIDTH * 2;
}";
    let mut server = hover_test_server().await;
    server
        .send_request(build_did_open_at(package.clone(), initial))
        .await;
    wait_for_refresh(&mut server).await;
    server
        .send_request(build_did_open_at(top.clone(), source))
        .await;
    wait_for_refresh(&mut server).await;
    let before = request_hover(&mut server, &top, 2, source, "_data", 0)
        .await
        .unwrap();
    assert!(hover_markdown(&before).contains("Width: `8 bits`"));
    change_and_wait_for_refresh(
        &mut server,
        &package,
        "package Types { const WIDTH: u32 = 16; }",
    )
    .await;
    let after = request_hover(&mut server, &top, 3, source, "_data", 0)
        .await
        .unwrap();
    let markdown = hover_markdown(&after);
    assert!(markdown.contains("Width: `16 bits`"), "{markdown}");
    let constant = request_hover(&mut server, &top, 4, source, "DOUBLE", 0)
        .await
        .unwrap();
    let markdown = hover_markdown(&constant);
    assert!(markdown.contains("Value: `32 (0x20)`"), "{markdown}");

    // Discard the unsaved package edit and reload its original value from disk.
    server
        .send_request(
            Request::build("textDocument/didClose")
                .params(json!({"textDocument": {"uri": package}}))
                .finish(),
        )
        .await;
    wait_for_refresh(&mut server).await;
    let restored = request_hover(&mut server, &top, 5, source, "_data", 0)
        .await
        .unwrap();
    let markdown = hover_markdown(&restored);
    assert!(markdown.contains("Width: `8 bits`"), "{markdown}");
}

#[tokio::test]
#[ntest::timeout(10000)]
async fn hover_distinguishes_instance_overrides_from_declaration_defaults() {
    let (_project, uri) = editor_project();
    let source = "module Child #(param WIDTH: u32 = 8) (data: input logic<WIDTH>) {}
module Top (inp: input logic<16>, data: input logic<32>) {
    inst first: Child #(WIDTH: 16) (data: inp);
    inst second: Child #(WIDTH: 32) (data);
}";
    let mut server = hover_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;
    wait_for_refresh(&mut server).await;
    for (id, needle, expected) in [
        (2, "data: inp);", "Width: `16 bits`"),
        (3, "WIDTH: 16", "Value: `16 (0x10)`"),
        (4, "data);", "Width: `32 bits`"),
        (5, "WIDTH: 32", "Value: `32 (0x20)`"),
        (6, "data: input logic<WIDTH>", "Width: `8 bits`"),
        (7, "WIDTH: u32", "Value: `8`"),
    ] {
        let hover = request_hover(&mut server, &uri, id, source, needle, 0)
            .await
            .unwrap();
        let markdown = hover_markdown(&hover);
        let callee = markdown.split("**Local Argument**").next().unwrap();
        assert!(callee.contains(expected), "{needle}: {markdown}");
    }
}

async fn full_cap_test_server() -> TestServer {
    let mut server = TestServer::new(Backend::new);
    server
        .send_request(
            Request::build("initialize")
                .params(json!({
                    "capabilities": {
                        "textDocument": {
                            "completion": {"completionItem": {"snippetSupport": true, "resolveSupport": {"properties": ["documentation", "detail"]}}},
                            "definition": {"linkSupport": true},
                            "declaration": {"linkSupport": true},
                            "typeDefinition": {"linkSupport": true},
                            "implementation": {"linkSupport": true},
                            "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                            "codeAction": {"codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor"]}}}
                        },
                        "workspace": {
                            "semanticTokens": {"refreshSupport": true},
                            "symbol": {"resolveSupport": {"properties": ["location.range"]}},
                            "codeLens": {"refreshSupport": true},
                            "inlayHint": {"refreshSupport": true},
                            "workspaceFolders": true
                        }
                    }
                }))
                .id(1)
                .finish(),
        )
        .await;
    server.recv_response_skipping().await;
    server.send_request(build_initialized()).await;
    server
}

async fn lsp_request(
    server: &mut TestServer,
    id: i64,
    method: &'static str,
    params: Value,
) -> Value {
    server
        .send_request(Request::build(method).params(params).id(id).finish())
        .await;
    let res = server.recv_response_skipping().await;
    res["result"].clone()
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn incremental_sync_links_references_workspace_symbols_and_token_range() {
    let (_project, uri) = editor_project();
    let initial =
        "package P {\n    const WIDTH: u32 = 8;\n}\nmodule M (x: input logic<P::WIDTH>) {}\n";
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), initial))
        .await;
    wait_for_refresh(&mut server).await;

    // Incremental edit with astral emoji replacing line 1 constant value + inserting a new signal.
    let replace_start = find_utf16_position(initial, "8;", 0);
    let replace_end = Position::new(replace_start.line, replace_start.character + 1);
    server
        .send_request(
            Request::build("textDocument/didChange")
                .params(json!({
                    "textDocument": {"uri": uri, "version": 2},
                    "contentChanges": [
                        {
                            "range": {"start": replace_start, "end": replace_end},
                            "text": "16 /* 🦀 */"
                        }
                    ]
                }))
                .finish(),
        )
        .await;
    wait_for_refresh(&mut server).await;
    let updated = "package P {\n    const WIDTH: u32 = 16 /* 🦀 */;\n}\nmodule M (x: input logic<P::WIDTH>) {}\n";

    // LocationLink support on definition.
    let width_ref = find_utf16_position(updated, "WIDTH>)", 0);
    let def = lsp_request(
        &mut server,
        2,
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": width_ref}),
    )
    .await;
    let links: Vec<LocationLink> = serde_json::from_value(def).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target_uri, uri);
    assert_eq!(links[0].target_selection_range.start.line, 1);

    // References honor includeDeclaration = false vs true.
    let refs_no_decl = lsp_request(
        &mut server,
        3,
        "textDocument/references",
        json!({
            "textDocument": {"uri": uri},
            "position": width_ref,
            "context": {"includeDeclaration": false}
        }),
    )
    .await;
    assert_eq!(refs_no_decl.as_array().unwrap().len(), 1);

    let refs_with_decl = lsp_request(
        &mut server,
        4,
        "textDocument/references",
        json!({
            "textDocument": {"uri": uri},
            "position": width_ref,
            "context": {"includeDeclaration": true}
        }),
    )
    .await;
    assert_eq!(refs_with_decl.as_array().unwrap().len(), 2);

    // Workspace symbols + resolve.
    let syms = lsp_request(&mut server, 5, "workspace/symbol", json!({"query": "wid"})).await;
    let nested: Vec<WorkspaceSymbol> = serde_json::from_value(syms).unwrap();
    let wid = nested.iter().find(|s| s.name == "WIDTH").unwrap().clone();
    let resolved = lsp_request(
        &mut server,
        6,
        "workspaceSymbol/resolve",
        serde_json::to_value(wid).unwrap(),
    )
    .await;
    let resolved: WorkspaceSymbol = serde_json::from_value(resolved).unwrap();
    assert!(matches!(resolved.location, OneOf::Left(_)));

    // SemanticTokens range covering only line 3 (`module M ...`).
    let tok_range = lsp_request(
        &mut server,
        7,
        "textDocument/semanticTokens/range",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 40}}
        }),
    )
    .await;
    let tokens: SemanticTokens = serde_json::from_value(tok_range).unwrap();
    assert!(!tokens.data.is_empty());
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn semantic_completion_scoped_member_and_resolve() {
    let (_project, uri) = editor_project();
    let valid = "package MyPkg {\n    struct Packet { val: logic<8>, flag: logic }\n    const PACKED_PARAM: u32 = 4;\n}\nmodule Top {\n    var p: MyPkg::Packet;\n    let a: u32 = MyPkg::PACKED_PARAM;\n    let b: logic = p.flag;\n}\n";
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), valid))
        .await;
    wait_for_refresh(&mut server).await;

    // Trigger scoped completion right after `MyPkg::` (even when typing `MyPkg::P`).
    let typing_scoped = valid.replace("MyPkg::PACKED_PARAM;", "MyPkg::\n");
    let pos_scoped = find_utf16_position(&typing_scoped, "MyPkg::", 0);
    let pos_scoped = Position::new(
        pos_scoped.line,
        pos_scoped.character + "MyPkg::".len() as u32,
    );
    server
        .send_request(
            Request::build("textDocument/didChange")
                .params(json!({
                    "textDocument": {"uri": uri, "version": 2},
                    "contentChanges": [{"text": typing_scoped}]
                }))
                .finish(),
        )
        .await;
    let items = lsp_request(
        &mut server,
        10,
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": pos_scoped,
            "context": {"triggerKind": 2, "triggerCharacter": ":"}
        }),
    )
    .await;
    let arr: Vec<CompletionItem> = serde_json::from_value(items).unwrap();
    let param_item = arr
        .iter()
        .find(|i| i.label == "PACKED_PARAM")
        .expect("expected PACKED_PARAM in MyPkg:: completion")
        .clone();
    assert!(arr.iter().all(|i| i.label != "module"));

    let resolved = lsp_request(
        &mut server,
        11,
        "completionItem/resolve",
        serde_json::to_value(param_item).unwrap(),
    )
    .await;
    let resolved: CompletionItem = serde_json::from_value(resolved).unwrap();
    assert!(resolved.detail.is_some());

    // Now restore valid buffer and verify dot member completion + resolve.
    change_and_wait_for_refresh(&mut server, &uri, valid).await;
    let dot_pos = find_utf16_position(valid, "p.flag", 0);
    let dot_pos = Position::new(dot_pos.line, dot_pos.character + "p.".len() as u32);
    let member_items = lsp_request(
        &mut server,
        12,
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": dot_pos,
            "context": {"triggerKind": 2, "triggerCharacter": "."}
        }),
    )
    .await;
    let member_arr: Vec<CompletionItem> = serde_json::from_value(member_items).unwrap();
    assert!(member_arr.iter().any(|i| i.label == "val"));
    assert!(member_arr.iter().any(|i| i.label == "flag"));

    // Typing the trigger itself leaves the expression temporarily unparseable.
    let typing_dot = valid.replace("p.flag;", "p.");
    server
        .send_request(
            Request::build("textDocument/didChange")
                .params(json!({
                    "textDocument": {"uri": uri, "version": 4},
                    "contentChanges": [{"text": typing_dot}]
                }))
                .finish(),
        )
        .await;
    let items = lsp_request(
        &mut server,
        13,
        "textDocument/completion",
        json!({
            "textDocument": {"uri": uri},
            "position": dot_pos,
            "context": {"triggerKind": 2, "triggerCharacter": "."}
        }),
    )
    .await;
    let fields: Vec<CompletionItem> = serde_json::from_value(items).unwrap();
    assert_eq!(fields.len(), 2);
    for field in fields {
        assert_eq!(field.kind, Some(CompletionItemKind::FIELD));
        assert!(member_arr.iter().any(|item| item.label == field.label));
    }
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn navigation_symbols_highlights_folding_selection_and_formatting() {
    let (project, uri) = editor_project();
    let sv_path = project.path().join("inc.sv");
    std::fs::write(&sv_path, "`define OK 1\n").unwrap();

    let source = concat!(
        "include (inline, \"inc.sv\");\n",
        "proto interface BusProto { var data: logic<8>; }\n",
        "interface Bus for BusProto {\n",
        "    var data: logic<8>;\n",
        "}\n",
        "module Top {\n",
        "    struct Pair { a: logic, b: logic }\n",
        "    var p: Pair;\n",
        "    always_comb {\n",
        "        p.a = 1;\n",
        "        let _x: logic = p.a;\n",
        "    }\n",
        "}\n",
    );
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;
    wait_for_refresh(&mut server).await;

    // Document symbols hierarchy.
    let doc_syms = lsp_request(
        &mut server,
        20,
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": uri}}),
    )
    .await;
    let syms: Vec<DocumentSymbol> = serde_json::from_value(doc_syms).unwrap();
    let top = syms.iter().find(|s| s.name == "Top").unwrap();
    assert!(
        top.children
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.name == "Pair")
    );

    // Document highlights (Write vs Read on `p`).
    let p_write = find_utf16_position(source, "p.a = 1", 0);
    let hl = lsp_request(
        &mut server,
        21,
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": p_write}),
    )
    .await;
    let hl: Vec<DocumentHighlight> = serde_json::from_value(hl).unwrap();
    assert!(
        hl.iter()
            .any(|h| h.kind == Some(DocumentHighlightKind::WRITE))
    );
    assert!(
        hl.iter()
            .any(|h| h.kind == Some(DocumentHighlightKind::READ))
    );

    // Type definition from `p` -> `struct Pair`.
    let td = lsp_request(
        &mut server,
        22,
        "textDocument/typeDefinition",
        json!({"textDocument": {"uri": uri}, "position": p_write}),
    )
    .await;
    let td_links: Vec<LocationLink> = serde_json::from_value(td).unwrap();
    assert_eq!(td_links[0].target_selection_range.start.line, 6);

    // Implementation from `BusProto` -> `Bus`.
    let proto_pos = find_utf16_position(source, "BusProto {", 0);
    let imp = lsp_request(
        &mut server,
        23,
        "textDocument/implementation",
        json!({"textDocument": {"uri": uri}, "position": proto_pos}),
    )
    .await;
    let imp_links: Vec<LocationLink> = serde_json::from_value(imp).unwrap();
    assert!(
        imp_links
            .iter()
            .any(|l| l.target_selection_range.start.line == 2)
    );

    // Declaration from `Bus` -> `BusProto`.
    let bus_pos = find_utf16_position(source, "Bus for BusProto", 0);
    let decl = lsp_request(
        &mut server,
        24,
        "textDocument/declaration",
        json!({"textDocument": {"uri": uri}, "position": bus_pos}),
    )
    .await;
    let decl_links: Vec<LocationLink> = serde_json::from_value(decl).unwrap();
    assert_eq!(decl_links[0].target_selection_range.start.line, 1);

    // Folding ranges, selection ranges, document links, and include goto_definition.
    let folds = lsp_request(
        &mut server,
        25,
        "textDocument/foldingRange",
        json!({"textDocument": {"uri": uri}}),
    )
    .await;
    assert!(!folds.as_array().unwrap().is_empty());

    let sel = lsp_request(
        &mut server,
        26,
        "textDocument/selectionRange",
        json!({"textDocument": {"uri": uri}, "positions": [p_write]}),
    )
    .await;
    let sels: Vec<SelectionRange> = serde_json::from_value(sel).unwrap();
    assert!(sels[0].parent.is_some());

    let links = lsp_request(
        &mut server,
        27,
        "textDocument/documentLink",
        json!({"textDocument": {"uri": uri}}),
    )
    .await;
    let links: Vec<DocumentLink> = serde_json::from_value(links).unwrap();
    assert!(
        links[0]
            .target
            .as_ref()
            .unwrap()
            .as_str()
            .ends_with("inc.sv")
    );

    let inc_pos = find_utf16_position(source, "inc.sv", 0);
    let inc_def = lsp_request(
        &mut server,
        28,
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": inc_pos}),
    )
    .await;
    let inc_loc: Location = serde_json::from_value(inc_def).unwrap();
    assert!(inc_loc.uri.as_str().ends_with("inc.sv"));

    // Range formatting produces surgical edits only within the requested line range.
    let unformatted = format!(
        "include (inline, \"inc.sv\");\nproto interface BusProto {{ var data: logic<8>; }}\n{}\n",
        source
            .replace("p.a = 1;", "p.a=1;")
            .lines()
            .skip(2)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let unformatted = unformatted.replace("var data: logic<8>;", "var   data:   logic<8>;");
    change_and_wait_for_refresh(&mut server, &uri, &unformatted).await;
    let fmt_line = find_utf16_position(&unformatted, "p.a=1;", 0).line;
    let fmt_edits = lsp_request(
        &mut server,
        29,
        "textDocument/rangeFormatting",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": fmt_line, "character": 0}, "end": {"line": fmt_line, "character": 20}},
            "options": {"tabSize": 4, "insertSpaces": true}
        }),
    )
    .await;
    let fmt_edits: Vec<TextEdit> = serde_json::from_value(fmt_edits).unwrap();
    assert!(!fmt_edits.is_empty());
    assert!(
        fmt_edits.iter().any(|e| e.new_text.contains("p.a = 1")),
        "expected formatted assignment in {fmt_edits:?}"
    );
    assert!(
        fmt_edits.iter().all(|e| e.range.start.line > 2),
        "range formatting should exclude unrequested earlier lines: {fmt_edits:?}"
    );

    // Workspace watched Veryl.toml + workspace folder change notifications are accepted cleanly.
    let manifest_uri = Url::from_file_path(project.path().join("Veryl.toml")).unwrap();
    server
        .send_request(
            Request::build("workspace/didChangeWatchedFiles")
                .params(json!({"changes": [{"uri": manifest_uri, "type": 2}]}))
                .finish(),
        )
        .await;
    server
        .send_request(
            Request::build("workspace/didChangeWorkspaceFolders")
                .params(json!({
                    "event": {
                        "added": [{"uri": Url::from_file_path(project.path()).unwrap(), "name": "prj"}],
                        "removed": []
                    }
                }))
                .finish(),
        )
        .await;
    // Server still responds cleanly after manifest reload and folder update.
    let syms_after = lsp_request(
        &mut server,
        290,
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": uri}}),
    )
    .await;
    assert!(!syms_after.as_array().unwrap().is_empty());
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn rename_shorthand_code_actions_and_signature_help() {
    let (_project, uri) = editor_project();
    let source = concat!(
        "module Child (\n",
        "    clk: input clock,\n",
        "    rst: input reset,\n",
        ") {}\n",
        "module Top (\n",
        "    clk: input clock,\n",
        "    rst: input reset,\n",
        ") {\n",
        "    function add (a: input u32, b: input u32) -> u32 {\n",
        "        return a + b;\n",
        "    }\n",
        "    var unused_sig: logic;\n",
        "    let sum: u32 = add(1, 2);\n",
        "    inst u_child: Child (clk);\n",
        "}\n",
    );
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;
    wait_for_refresh(&mut server).await;

    // PrepareRename rejects keyword and accepts local `clk`.
    let kw_pos = find_utf16_position(source, "module Top", 0);
    let kw_prep = lsp_request(
        &mut server,
        30,
        "textDocument/prepareRename",
        json!({"textDocument": {"uri": uri}, "position": kw_pos}),
    )
    .await;
    assert!(kw_prep.is_null());

    let local_clk = find_utf16_position(source, "clk: input clock,\n    rst: input reset,\n) {", 1);
    let prep = lsp_request(
        &mut server,
        31,
        "textDocument/prepareRename",
        json!({"textDocument": {"uri": uri}, "position": local_clk}),
    )
    .await;
    assert!(!prep.is_null());

    // Rename `Top::clk` expands shorthand `(clk)` -> `(clk: sys_clk)` while keeping port `clk`.
    let edit = lsp_request(
        &mut server,
        32,
        "textDocument/rename",
        json!({"textDocument": {"uri": uri}, "position": local_clk, "newName": "sys_clk"}),
    )
    .await;
    let edit: WorkspaceEdit = serde_json::from_value(edit).unwrap();
    let changes = edit.changes.unwrap();
    let file_edits = &changes[&uri];
    assert!(
        file_edits.iter().any(|e| e.new_text == "clk: sys_clk"),
        "expected shorthand expansion, got {file_edits:?}"
    );

    // Renaming `Child`'s port `clk` also expands shorthand `(clk)` -> `(child_clk: clk)`.
    let child_clk =
        find_utf16_position(source, "clk: input clock,\n    rst: input reset,\n) {}", 0);
    let port_edit = lsp_request(
        &mut server,
        35,
        "textDocument/rename",
        json!({"textDocument": {"uri": uri}, "position": child_clk, "newName": "child_clk"}),
    )
    .await;
    let port_edit: WorkspaceEdit = serde_json::from_value(port_edit).unwrap();
    let port_edits = &port_edit.changes.unwrap()[&uri];
    assert!(
        port_edits.iter().any(|e| e.new_text == "child_clk: clk"),
        "expected child port shorthand expansion, got {port_edits:?}"
    );

    // CodeAction on missing ports of `inst u_child: Child (clk);` and unused_variable.
    let inst_pos = find_utf16_position(source, "u_child: Child", 0);
    let inst_actions: Vec<CodeAction> = serde_json::from_value(
        lsp_request(
            &mut server,
            33,
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri},
                "range": {"start": inst_pos, "end": inst_pos},
                "context": {"diagnostics": []}
            }),
        )
        .await,
    )
    .unwrap();
    let connect_action = inst_actions
        .iter()
        .find(|a| a.title.contains("Connect missing ports"))
        .expect("expected Connect missing ports refactor");
    assert!(
        serde_json::to_string(connect_action)
            .unwrap()
            .contains("rst"),
        "expected missing port `rst` in action: {connect_action:?}"
    );

    let unused_pos = find_utf16_position(source, "unused_sig:", 0);
    let unused_actions: Vec<CodeAction> = serde_json::from_value(
        lsp_request(
            &mut server,
            36,
            "textDocument/codeAction",
            json!({
                "textDocument": {"uri": uri},
                "range": {"start": unused_pos, "end": unused_pos},
                "context": {
                    "diagnostics": [{
                        "range": {"start": unused_pos, "end": Position::new(unused_pos.line, unused_pos.character + 10)},
                        "code": "unused_variable",
                        "message": "unused_sig is unused",
                        "data": {"unusedRename": "_unused_sig"}
                    }]
                }
            }),
        )
        .await,
    )
    .unwrap();
    assert!(
        unused_actions
            .iter()
            .any(|a| a.title.contains("_unused_sig"))
    );

    // SignatureHelp inside `add(1, 2)`.
    let arg2_pos = find_utf16_position(source, "2);", 0);
    let sig = lsp_request(
        &mut server,
        34,
        "textDocument/signatureHelp",
        json!({
            "textDocument": {"uri": uri},
            "position": arg2_pos
        }),
    )
    .await;
    let sig: SignatureHelp = serde_json::from_value(sig).unwrap();
    assert_eq!(sig.active_parameter, Some(1));
    assert_eq!(sig.signatures[0].parameters.as_ref().unwrap().len(), 2);
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn inlay_hints_call_hierarchy_code_lens_ifdef_and_tolerant_parse() {
    let (_project, uri) = editor_project();
    let source = concat!(
        "module Leaf (x: input u32) {}\n",
        "module Top (\n",
        "    a: input u32,\n",
        ") {\n",
        "    const DOUBLE: u32 = 2 * 4;\n",
        "    function helper (v: input u32) -> u32 {\n",
        "        return v + 1;\n",
        "    }\n",
        "    let inferred = helper(10);\n",
        "    #[ifdef(NONEXISTENT_FLAG)]\n",
        "    var gated: logic;\n",
        "    inst u_leaf: Leaf (x: a + inferred);\n",
        "}\n",
    );
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;

    // Inspect published diagnostics first for the inactive #[ifdef].
    let mut saw_inactive_hint = false;
    loop {
        let msg = server.recv_notification().await;
        if msg.method() == "textDocument/publishDiagnostics" {
            let diags = msg.params().unwrap()["diagnostics"].as_array().unwrap();
            if diags.iter().any(|d| d["code"] == "inactive_ifdef") {
                saw_inactive_hint = true;
            }
        }
        if msg.method() == "workspace/semanticTokens/refresh" {
            break;
        }
    }
    assert!(saw_inactive_hint, "expected inactive_ifdef diagnostic hint");

    // InlayHints: inferred type `: u32` on `inferred`, evaluated `= 8` on `DOUBLE`, parameter `v:` on `helper(10)`.
    let hints = lsp_request(
        &mut server,
        40,
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 15, "character": 0}}
        }),
    )
    .await;
    let hints: Vec<InlayHint> = serde_json::from_value(hints).unwrap();
    let labels: Vec<String> = hints
        .iter()
        .map(|h| match &h.label {
            InlayHintLabel::String(s) => s.clone(),
            _ => String::new(),
        })
        .collect();
    assert!(
        labels
            .iter()
            .any(|l| l.contains("bit<32>") || l.contains("u32")),
        "hints: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("= 8")),
        "hints: {labels:?}"
    );
    assert!(labels.iter().any(|l| l == "v:"), "hints: {labels:?}");

    let resolved_hint = lsp_request(
        &mut server,
        41,
        "inlayHint/resolve",
        serde_json::to_value(
            hints
                .iter()
                .find(|h| h.data.as_ref().is_some_and(|d| d["kind"] == "value"))
                .unwrap(),
        )
        .unwrap(),
    )
    .await;
    let resolved_hint: InlayHint = serde_json::from_value(resolved_hint).unwrap();
    let Some(InlayHintTooltip::MarkupContent(tooltip)) = resolved_hint.tooltip else {
        panic!("expected a Markdown tooltip for the constant");
    };
    assert!(
        tooltip.value.contains("Width: `32 bits`"),
        "{}",
        tooltip.value
    );

    // CallHierarchy for module `Top` -> outgoing `Leaf` and function `helper` -> incoming `Top`.
    let top_pos = find_utf16_position(source, "Top (", 0);
    let prepared = lsp_request(
        &mut server,
        42,
        "textDocument/prepareCallHierarchy",
        json!({"textDocument": {"uri": uri}, "position": top_pos}),
    )
    .await;
    let prepared: Vec<CallHierarchyItem> = serde_json::from_value(prepared).unwrap();
    let outgoing = lsp_request(
        &mut server,
        43,
        "callHierarchy/outgoingCalls",
        json!({"item": prepared[0]}),
    )
    .await;
    let outgoing: Vec<CallHierarchyOutgoingCall> = serde_json::from_value(outgoing).unwrap();
    assert!(outgoing.iter().any(|o| o.to.name == "Leaf"));

    let leaf_pos = find_utf16_position(source, "Leaf (", 0);
    let leaf_prep: Vec<CallHierarchyItem> = serde_json::from_value(
        lsp_request(
            &mut server,
            44,
            "textDocument/prepareCallHierarchy",
            json!({"textDocument": {"uri": uri}, "position": leaf_pos}),
        )
        .await,
    )
    .unwrap();
    let incoming: Vec<CallHierarchyIncomingCall> = serde_json::from_value(
        lsp_request(
            &mut server,
            45,
            "callHierarchy/incomingCalls",
            json!({"item": leaf_prep[0]}),
        )
        .await,
    )
    .unwrap();
    assert!(incoming.iter().any(|i| i.from.name == "Top"));

    // CodeLens.
    let lenses: Vec<CodeLens> = serde_json::from_value(
        lsp_request(
            &mut server,
            46,
            "textDocument/codeLens",
            json!({"textDocument": {"uri": uri}}),
        )
        .await,
    )
    .unwrap();
    assert!(lenses.iter().any(|l| {
        l.command
            .as_ref()
            .is_some_and(|c| c.title.contains("reference"))
    }));

    // Tolerant partial parsing with two syntax errors preserves fresh DocumentSymbol outline.
    let broken = concat!(
        "module BrokenA {\n",
        "    let x: logic = ;\n",
        "    var survived_a: logic;\n",
        "}\n",
        "module HealthyB {\n",
        "    var ok_b: logic;\n",
        "    let y: logic = ;\n",
        "}\n",
    );
    server
        .send_request(
            Request::build("textDocument/didChange")
                .params(json!({
                    "textDocument": {"uri": uri, "version": 2},
                    "contentChanges": [{"text": broken}]
                }))
                .finish(),
        )
        .await;
    loop {
        let msg = server.recv_notification().await;
        if msg.method() == "textDocument/publishDiagnostics" {
            let diags = msg.params().unwrap()["diagnostics"].as_array().unwrap();
            assert!(
                diags.len() >= 2,
                "expected multiple syntax errors, got {diags:?}"
            );
            break;
        }
    }
    let broken_syms: Vec<DocumentSymbol> = serde_json::from_value(
        lsp_request(
            &mut server,
            47,
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri}}),
        )
        .await,
    )
    .unwrap();
    assert!(broken_syms.iter().any(|s| s.name == "HealthyB"));
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn inlay_hints_skip_wide_non_scalar_and_loop_constants() {
    let (_project, uri) = editor_project();
    let source = concat!(
        "module Top {\n",
        "    struct Pair {\n",
        "        a: bit<8>,\n",
        "        b: bit<8>,\n",
        "    }\n",
        "    const SCALAR64: bit<64> = 64'h2a;\n",
        "    const WIDE65: bit<65> = 65'h2b;\n",
        "    const PACKED2D: bit<2, 4> = '0;\n",
        "    const PACKED_STRUCT: Pair = Pair'{a: 1, b: 2};\n",
        "    for i in 0..3 :gen_loop {\n",
        "        const INVARIANT_IN_GEN: bbool = false;\n",
        "        const UNANNOTATED_IN_GEN = 32'h3;\n",
        "    }\n",
        "    always_comb {\n",
        "        for j in 0..2 {\n",
        "            const IN_PROC_LOOP: u32 = 9;\n",
        "        }\n",
        "    }\n",
        "    const AFTER_LOOP: u32 = 10 + 5;\n",
        "}\n",
    );
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;

    loop {
        let msg = server.recv_notification().await;
        if msg.method() == "workspace/semanticTokens/refresh" {
            break;
        }
    }

    let hints = lsp_request(
        &mut server,
        100,
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 25, "character": 0}}
        }),
    )
    .await;
    let hints: Vec<InlayHint> = serde_json::from_value(hints).unwrap();
    let line_of = |needle: &str| find_utf16_position(source, needle, 0).line;

    let value_hints_on_line = |line: u32| -> Vec<String> {
        hints
            .iter()
            .filter(|h| {
                h.position.line == line && h.data.as_ref().is_some_and(|d| d["kind"] == "value")
            })
            .filter_map(|h| match &h.label {
                InlayHintLabel::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    };

    assert_eq!(
        value_hints_on_line(line_of("SCALAR64")),
        vec!["= 42 (0x2a)".to_string()]
    );
    assert!(
        value_hints_on_line(line_of("WIDE65")).is_empty(),
        "{hints:?}"
    );
    assert!(
        value_hints_on_line(line_of("PACKED2D")).is_empty(),
        "{hints:?}"
    );
    assert!(
        value_hints_on_line(line_of("PACKED_STRUCT")).is_empty(),
        "{hints:?}"
    );
    assert!(
        value_hints_on_line(line_of("INVARIANT_IN_GEN")).is_empty(),
        "{hints:?}"
    );
    assert!(
        value_hints_on_line(line_of("UNANNOTATED_IN_GEN")).is_empty(),
        "{hints:?}"
    );
    assert!(
        value_hints_on_line(line_of("IN_PROC_LOOP")).is_empty(),
        "{hints:?}"
    );
    assert_eq!(
        value_hints_on_line(line_of("AFTER_LOOP")),
        vec!["= 15 (0xf)".to_string()]
    );

    // Unannotated const inside a loop keeps its inferred type hint, without a value tooltip.
    let gen_type_hint = hints
        .iter()
        .find(|h| {
            h.position.line == line_of("UNANNOTATED_IN_GEN")
                && h.data.as_ref().is_some_and(|d| d["kind"] == "type")
        })
        .expect("expected inferred type hint inside generate loop");
    let resolved: InlayHint = serde_json::from_value(
        lsp_request(
            &mut server,
            101,
            "inlayHint/resolve",
            serde_json::to_value(gen_type_hint).unwrap(),
        )
        .await,
    )
    .unwrap();
    let Some(InlayHintTooltip::MarkupContent(tooltip)) = resolved.tooltip else {
        panic!("expected Markdown tooltip for type hint");
    };
    assert!(!tooltip.value.contains("Value:"), "{}", tooltip.value);
}

#[tokio::test]
#[ntest::timeout(20000)]
async fn inlay_hints_place_value_after_function_call_expression() {
    let (_project, uri) = editor_project();
    let source = concat!(
        "module Top #(\n",
        "    param WIDTH: u32 = 16,\n",
        "    param COUNT: u32 = 4,\n",
        ") {\n",
        "    const OUT_WIDTH: u32 = WIDTH + $clog2(COUNT);\n",
        "}\n",
    );
    let mut server = full_cap_test_server().await;
    server
        .send_request(build_did_open_at(uri.clone(), source))
        .await;

    loop {
        let msg = server.recv_notification().await;
        if msg.method() == "workspace/semanticTokens/refresh" {
            break;
        }
    }

    let hints = lsp_request(
        &mut server,
        102,
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 6, "character": 0}}
        }),
    )
    .await;
    let hints: Vec<InlayHint> = serde_json::from_value(hints).unwrap();
    let line = find_utf16_position(source, "OUT_WIDTH", 0).line;
    let hint = hints
        .iter()
        .find(|h| h.position.line == line && h.data.as_ref().is_some_and(|d| d["kind"] == "value"))
        .expect("expected evaluated value hint on OUT_WIDTH");
    let semi_pos = find_utf16_position(source, "(COUNT);", 0);
    let expected_pos = Position::new(semi_pos.line, semi_pos.character + "(COUNT)".len() as u32);
    assert_eq!(hint.position, expected_pos, "{hint:?}");
    let InlayHintLabel::String(label) = &hint.label else {
        panic!("expected string inlay hint label, got {:?}", hint.label);
    };
    assert_eq!(label, "= 18 (0x12)");
}
