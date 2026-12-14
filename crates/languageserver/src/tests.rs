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
    assert!(md_enum.contains("Width: 2 bits"), "{md_enum}");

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
    assert!(md_mask.contains("Width: 8 bits"), "{md_mask}");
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
    assert!(md_inferred.contains("Width: 8 bits"), "{md_inferred}");

    // Array variable with typedef element type.
    let h_arr = request_hover(&mut server, &uri, id(), source, "arr: Types::Word", 0)
        .await
        .unwrap();
    let md_arr = hover_markdown(&h_arr);
    assert!(md_arr.contains("var arr: Types::Word [4]"), "{md_arr}");
    assert!(
        md_arr.contains("Width: 32 bits per element (128 bits total)"),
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
    assert!(hover_markdown(&before).contains("Width: 8 bits"));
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
    assert!(markdown.contains("Width: 16 bits"), "{markdown}");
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
    assert!(markdown.contains("Width: 8 bits"), "{markdown}");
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
        (2, "data: inp);", "Width: 16 bits"),
        (3, "WIDTH: 16", "Value: `16 (0x10)`"),
        (4, "data);", "Width: 32 bits"),
        (5, "WIDTH: 32", "Value: `32 (0x20)`"),
        (6, "data: input logic<WIDTH>", "Width: 8 bits"),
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
