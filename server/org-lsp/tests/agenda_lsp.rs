//! The agenda over the protocol: a client opens it, moves through it and
//! acts on entries, and the server answers the way an editor would see it.

use std::path::PathBuf;
use std::thread::JoinHandle;

use expect_test::expect;
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response, ResponseError};
use serde_json::{json, Value};

const VIEW: &str = "org-agenda:/Org%20Agenda";

const WORK: &str = "\
#+CATEGORY: work
* TODO [#A] Write report :office:
SCHEDULED: <2026-05-18 Mon 09:00>
* TODO Call [[https://example.com][the client]]
DEADLINE: <2026-05-20 Wed>
* Meeting <2026-05-19 Tue 14:00-15:00>
";

const HOME: &str = "\
* TODO Water plants
SCHEDULED: <2026-05-16 Sat +1w>
* DONE Buy milk
";

/// A client that answers the server's requests and remembers them.
struct Client {
    connection: Connection,
    server: Option<JoinHandle<()>>,
    next_id: i32,
    /// Requests the server sent, oldest first.
    received: Vec<Request>,
    /// What to answer to `window/showMessageRequest`.
    choice: Option<String>,
    /// The version of the agenda document, as the editor counts it.
    view_version: i32,
    /// The version of the Org file that `edit` changes.
    file_version: i32,
    /// Leave requests to show a document unanswered, like an editor that
    /// has not got round to them yet. They wait in `held`.
    hold_show: bool,
    held: Vec<Request>,
    initialize: Value,
    /// Notifications the server sent, oldest first.
    notifications: Vec<Notification>,
}

impl Client {
    fn start(capabilities: Value, options: Value, root: Option<&str>) -> Client {
        private_state();
        // The tests' own options only, whatever configuration file the
        // machine has.
        let mut options = if options.is_null() { json!({}) } else { options };
        if let Some(fields) = options.as_object_mut() {
            fields.entry("config_file").or_insert(json!(false));
            // Shift and the arrows are Org's wherever they apply, as in
            // Emacs, unless a test says otherwise.
            fields.entry("org_support_shift_select").or_insert(json!(false));
            // The IDs an Emacs of the machine left in its
            // `org-id-locations-file` are not read.
            fields.entry("org_id_locations_file").or_insert(json!(NO_ID_LOCATIONS));
        }
        // An editor with org-lsp's plugin, unless the test says otherwise.
        let mut capabilities = capabilities;
        if capabilities.pointer("/experimental/orgClient").is_none() {
            capabilities["experimental"]["orgClient"] = json!(true);
        }
        let (server_side, client_side) = Connection::memory();
        let server = std::thread::spawn(move || org_lsp::run(server_side).expect("server runs"));
        let mut client = Client {
            connection: client_side,
            server: Some(server),
            next_id: 0,
            received: Vec::new(),
            choice: None,
            view_version: 0,
            file_version: 1,
            hold_show: false,
            held: Vec::new(),
            initialize: Value::Null,
            notifications: Vec::new(),
        };
        let params = json!({ "capabilities": capabilities, "initializationOptions": options, "rootUri": root });
        client.initialize = client.request("initialize", params).expect("initialize result");
        client.notify("initialized", json!({}));
        client
    }

    /// An editor that fetches the agenda from the server.
    fn editor(options: Value, root: Option<&str>) -> Client {
        let capabilities = json!({
            "workspace": { "textDocumentContent": { "dynamicRegistration": true }, "workspaceEdit": { "documentChanges": true } },
            "window": { "showDocument": { "support": true } },
            "general": { "positionEncodings": ["utf-8"] }
        });
        Client::start(capabilities, options, root)
    }

    /// An editor that also shows Org's date prompt.
    fn with_date_prompt(options: Value) -> Client {
        let capabilities = json!({
            "workspace": {
                "textDocumentContent": { "dynamicRegistration": true },
                "workspaceEdit": { "documentChanges": true },
                "semanticTokens": { "refreshSupport": true }
            },
            "window": { "showDocument": { "support": true } },
            "general": { "positionEncodings": ["utf-8"] },
            "experimental": { "orgDatePrompt": true }
        });
        Client::start(capabilities, options, None)
    }

    fn answer(&mut self, request: Request) {
        if self.hold_show && request.method == "window/showDocument" {
            self.held.push(request);
            return;
        }
        let result = match request.method.as_str() {
            "workspace/applyEdit" => json!({ "applied": true }),
            "window/showDocument" => json!({ "success": true }),
            "window/showMessageRequest" => match &self.choice {
                Some(title) => json!({ "title": title }),
                None => Value::Null,
            },
            _ => Value::Null,
        };
        self.connection.sender.send(Message::Response(Response::new_ok(request.id.clone(), result))).unwrap();
        self.received.push(request);
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_raw(method, params).map_err(|error| error.message)
    }

    /// Like `request`, with the whole error: its message and its data.
    fn request_raw(&mut self, method: &str, params: Value) -> Result<Value, ResponseError> {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        let request = Request { id: id.clone(), method: method.to_string(), params };
        self.connection.sender.send(Message::Request(request)).unwrap();
        loop {
            match self.connection.receiver.recv().expect("server answers") {
                Message::Response(response) if response.id == id => return response.response_result,
                Message::Request(request) => self.answer(request),
                Message::Notification(notification) => self.notifications.push(notification),
                _ => {}
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let notification = Notification { method: method.to_string(), params };
        self.connection.sender.send(Message::Notification(notification)).unwrap();
    }

    /// Wait until the server has handled everything sent so far.
    fn settle(&mut self) {
        let _ = self.request("org-lsp/test-sync", Value::Null);
        let _ = self.request("org-lsp/test-sync", Value::Null);
    }

    /// Run a command with the cursor at `line` of `uri`, and return the
    /// requests the server made while it worked.
    fn command(&mut self, command: &str, uri: &str, line: u32) -> Vec<Request> {
        self.received.clear();
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });
        self.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
            .unwrap_or_else(|error| panic!("{command} failed: {error}"));
        self.settle();
        std::mem::take(&mut self.received)
    }

    /// Run an editing command at `position` (line and character) of `uri`
    /// and apply the edit it asks for to `text`, as an editor would: the
    /// document changes, and the server hears about it.
    fn edit(
        &mut self,
        command: &str,
        uri: &str,
        position: (u32, u32),
        extra: Value,
        text: &mut String,
    ) -> Vec<Request> {
        self.received.clear();
        let mut context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": position.0, "character": position.1 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        self.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
            .unwrap_or_else(|error| panic!("{command} failed: {error}"));
        self.settle();
        let mut requests = std::mem::take(&mut self.received);
        if let Some(request) = requests.iter().find(|request| request.method == "workspace/applyEdit") {
            let (file, edits) = edits_of(request);
            *text = apply(text, &edits);
            self.file_version += 1;
            self.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": file, "version": self.file_version }, "contentChanges": [{ "text": text }] }),
            );
            self.settle();
            requests.append(&mut self.received);
        }
        requests
    }

    fn open(&self, uri: &str, text: &str) {
        self.open_as(uri, "org", text);
    }

    fn open_as(&self, uri: &str, language: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri, "languageId": language, "version": 1, "text": text } }),
        );
    }

    /// Open the agenda the way an editor does that was asked to show it:
    /// fetch its text and say that the document is open.
    fn show_view(&mut self) -> String {
        let text = self.view_text(VIEW);
        self.view_version = 1;
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": VIEW, "languageId": "org-agenda", "version": 1, "text": text } }),
        );
        text
    }

    /// Fetch the agenda again and report the new text, as an editor does
    /// when it is told that the view changed.
    fn refetch_view(&mut self) -> String {
        let text = self.view_text(VIEW);
        self.view_version += 1;
        self.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": VIEW, "version": self.view_version }, "contentChanges": [{ "text": text }] }),
        );
        text
    }

    /// Run a command on the open agenda and let the editor follow. Returns
    /// the requests the server made, before and after the editor fetched
    /// the new text, and that text.
    fn view_command(&mut self, command: &str, line: u32) -> (Vec<Request>, String) {
        let mut requests = self.command(command, VIEW, line);
        let text = self.refetch_view();
        self.settle();
        requests.append(&mut self.received);
        (requests, text)
    }

    fn view_text(&mut self, uri: &str) -> String {
        let result = self.request("workspace/textDocumentContent", json!({ "uri": uri })).unwrap();
        result["text"].as_str().expect("the view has text").to_string()
    }

    /// Wait, a minute at most, for what the server does in the background
    /// (Emacs's answers) to make `done` true.
    fn wait_until(&mut self, done: impl Fn(&mut Client) -> bool) {
        let start = std::time::Instant::now();
        while !done(self) {
            assert!(start.elapsed() < std::time::Duration::from_secs(60), "waited a minute");
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.settle();
        }
    }

    fn shutdown(mut self) {
        self.request("shutdown", Value::Null).unwrap();
        self.notify("exit", Value::Null);
        self.server.take().unwrap().join().expect("server exits cleanly");
    }
}

fn clock() -> Value {
    json!({ "clock": { "today": "2026-05-18", "now": "10:30" } })
}

fn methods(requests: &[Request]) -> Vec<&str> {
    requests.iter().map(|request| request.method.as_str()).collect()
}

/// The file and the text edits of a `workspace/applyEdit` request.
fn edits_of(request: &Request) -> (String, Vec<Value>) {
    assert_eq!(request.method, "workspace/applyEdit");
    let change = &request.params["edit"]["documentChanges"][0];
    (change["textDocument"]["uri"].as_str().unwrap().to_string(), change["edits"].as_array().unwrap().clone())
}

/// Apply edits to `text`. Positions count bytes, as the test client asks.
fn apply(text: &str, edits: &[Value]) -> String {
    let offset = |position: &Value| {
        let line = position["line"].as_u64().unwrap() as usize;
        let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
        start + position["character"].as_u64().unwrap() as usize
    };
    let mut out = text.to_string();
    for edit in edits.iter().rev() {
        let (start, end) = (offset(&edit["range"]["start"]), offset(&edit["range"]["end"]));
        out.replace_range(start..end, edit["newText"].as_str().unwrap());
    }
    out
}

#[test]
fn announces_the_agenda() {
    let client = Client::editor(json!({}), None);
    let capabilities = &client.initialize["capabilities"];
    assert_eq!(capabilities["workspace"]["textDocumentContent"]["schemes"], json!(["org-agenda"]));
    assert_eq!(capabilities["definitionProvider"], json!(true));
    let commands: Vec<&str> = capabilities["executeCommandProvider"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(commands.contains(&"org.agenda.list") && commands.contains(&"org.todo.next"));
    // The manifest: what editors build their keys and highlighting from.
    let manifest = &capabilities["experimental"]["org"];
    let table = manifest["commands"].as_array().unwrap();
    // Every command but those editors call on their own: while a date is
    // typed, before TAB folds, and to answer Emacs's question.
    assert_eq!(table.len() + 3, commands.len());
    assert!(commands.contains(&"org.date.preview") && commands.contains(&"org.cycle"));
    let find = |id: &str| table.iter().find(|command| command["command"] == id).unwrap();
    assert_eq!(
        find("org.agenda.goto")["keys"],
        json!([
            { "key": "RET", "in": "agenda", "preset": "emacs" },
            { "key": "<CR>", "in": "agenda", "preset": "vim" }
        ])
    );
    assert_eq!(
        find("org.agenda.goto.other")["keys"],
        json!([
            { "key": "TAB", "in": "agenda", "preset": "emacs" },
            { "key": "<Tab>", "in": "agenda", "preset": "vim" }
        ])
    );
    assert_eq!(find("org.todo.next")["edits"], true);
    assert_eq!(find("org.agenda.later")["edits"], false);
    assert_eq!(find("org.schedule")["input"], json!({ "kind": "date", "prompt": "Schedule" }));
    assert!(find("org.todo.next").get("input").is_none());
    assert_eq!(
        manifest["agenda"],
        json!({ "scheme": "org-agenda", "uri": VIEW, "fileName": "Agenda.org-agenda", "languageId": "org-agenda" })
    );
    // Every token of the legend is described, and the looks refer to it.
    let legend = &capabilities["semanticTokensProvider"]["legend"];
    let ids = |list: &Value| -> Vec<Value> { list.as_array().unwrap().iter().map(|item| item["id"].clone()).collect() };
    assert_eq!(Value::Array(ids(&manifest["tokenTypes"])), legend["tokenTypes"]);
    assert_eq!(Value::Array(ids(&manifest["tokenModifiers"])), legend["tokenModifiers"]);
    let today = manifest["highlights"].as_array().unwrap().iter().find(|look| look["token"] == "agendaDate.today");
    assert_eq!(today.unwrap()["vim"], json!(["@org.agenda.today", "@markup.strong"]));
    client.shutdown();
}

#[test]
fn closing_the_agenda_stops_rebuilding_it() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/home.org", HOME);
    client.command("org.agenda.list", "file:///org/home.org", 0);
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": VIEW } }));
    client.settle();
    // A change to a file no longer makes the server publish the view.
    client.received.clear();
    client.notify("textDocument/didSave", json!({ "textDocument": { "uri": "file:///org/home.org" } }));
    client.settle();
    assert_eq!(methods(&client.received), [] as [&str; 0]);
    let error = client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.later", "arguments": [] }))
        .unwrap_err();
    assert_eq!(error, "No agenda is open");
    // Fetching it again builds a fresh one.
    assert!(client.view_text(VIEW).starts_with("Week-agenda (W21):"));
    client.shutdown();
}

/// coc.nvim reads the agenda's file anew by closing it and opening it
/// again, and an edit made from the agenda can come in between: the file
/// it is for opened, changed, saved and asked about. The agenda stays the
/// one shown.
#[test]
fn keeps_the_agenda_the_client_opens_again_after_another_file() {
    let capabilities = json!({ "window": { "showDocument": { "support": true } } });
    let mut client = Client::start(capabilities, clock(), None);
    client.open("file:///org/work.org", WORK);
    let requests = client.command("org.agenda.todos", "file:///org/work.org", 0);
    let shown = requests.iter().find(|request| request.method == "window/showDocument").expect("the agenda shown");
    let agenda = shown.params["uri"].as_str().unwrap().to_string();
    let path = std::path::PathBuf::from(agenda.trim_start_matches("file://"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("Global list of TODO items"), "{text}");
    client.open(&agenda, &text);
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": agenda } }));
    client.open("file:///org/home.org", HOME);
    client.notify("textDocument/didSave", json!({ "textDocument": { "uri": "file:///org/home.org" } }));
    client.request("textDocument/foldingRange", json!({ "textDocument": { "uri": "file:///org/home.org" } })).unwrap();
    client.open(&agenda, &text);
    client.settle();
    let now = std::fs::read_to_string(&path).unwrap();
    assert!(now.starts_with("Global list of TODO items"), "{now}");
    assert!(now.contains("Water plants"), "{now}");
    client.shutdown();
}

/// A request about the agenda can come in between as well: the cursor
/// moved, or its tokens asked for. The client still shows the agenda, so it
/// stays, and the request is answered.
#[test]
fn keeps_the_agenda_asked_about_before_the_client_opens_it_again() {
    let capabilities = json!({ "window": { "showDocument": { "support": true } } });
    let mut client = Client::start(capabilities, clock(), None);
    client.open("file:///org/work.org", WORK);
    let requests = client.command("org.agenda.todos", "file:///org/work.org", 0);
    let shown = requests.iter().find(|request| request.method == "window/showDocument").expect("the agenda shown");
    let agenda = shown.params["uri"].as_str().unwrap().to_string();
    let path = std::path::PathBuf::from(agenda.trim_start_matches("file://"));
    let text = std::fs::read_to_string(&path).unwrap();
    client.open(&agenda, &text);
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": agenda } }));
    let line = text.lines().position(|line| line.contains("Write report")).unwrap();
    let cursor =
        json!({ "textDocument": { "uri": agenda }, "position": { "line": line, "character": 0 }, "width": 80 });
    let answer = client.request("org-lsp/agendaCursor", cursor).unwrap();
    assert_eq!(answer, json!({ "echo": "work.org" }));
    client.open(&agenda, &text);
    client.settle();
    let now = std::fs::read_to_string(&path).unwrap();
    assert!(now.starts_with("Global list of TODO items"), "{now}");
    client.shutdown();
}

/// VS Code keeps the agenda document a while after its editor closed, and
/// opens it to a server that starts again before it has an agenda. The
/// agenda shown later is that document, which VS Code does not open once
/// more: the server knows its text, and moves the cursor once it is current.
#[test]
fn takes_the_agenda_document_the_client_kept() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    client.open_as(VIEW, "org-agenda", "The agenda of an earlier server\n");
    client.view_version = 1;
    client.command("org.agenda.todos", "file:///org/work.org", 0);
    let text = client.refetch_view();
    client.settle();
    let line_of = |needle: &str| text.lines().position(|line| line.contains(needle)).unwrap();
    // `m` marks the line, and the cursor goes to the next entry.
    let (requests, marked) = client.view_command("org.agenda.bulk.mark", line_of("Write report") as u32);
    assert!(marked.lines().nth(line_of("Write report")).unwrap().starts_with("> "), "{marked}");
    let shown = requests.iter().rev().find(|request| request.method == "window/showDocument");
    assert_eq!(
        shown.map(|request| request.params["selection"]["start"]["line"].clone()),
        Some(json!(line_of("TODO Call")))
    );
    client.shutdown();
}

#[test]
fn opens_the_agenda_from_open_documents() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    client.open("file:///org/home.org", HOME);

    // The editor does not have the agenda yet: showing it makes it fetch the text.
    let requests = client.command("org.agenda.list", "file:///org/work.org", 0);
    assert_eq!(methods(&requests), ["workspace/textDocumentContent/refresh", "window/showDocument"]);
    let show = &requests[1].params;
    assert_eq!(show["uri"], VIEW);
    assert_eq!(show["takeFocus"], true);
    // The cursor goes to today's date.
    assert_eq!(show["selection"]["start"], json!({ "line": 1, "character": 0 }));

    expect![[r#"
        Week-agenda (W21):
        Monday     18 May 2026 W21
                       8:00...... ----------------
          work:        9:00...... Scheduled:  TODO [#A] Write report            :office:
                      10:00...... ----------------
                      10:30...... now - - - - - - - - - - - - - - - - - - - - - - - - -
                      12:00...... ----------------
                      14:00...... ----------------
                      16:00...... ----------------
                      18:00...... ----------------
                      20:00...... ----------------
          home:       Sched. 2x:  TODO Water plants
          work:       In   2 d.:  TODO Call the client
        Tuesday    19 May 2026
          work:       14:00-15:00 Meeting 
        Wednesday  20 May 2026
          work:       Deadline:   TODO Call the client
        Thursday   21 May 2026
        Friday     22 May 2026
        Saturday   23 May 2026
          home:       Scheduled:  TODO Water plants
        Sunday     24 May 2026
    "#]]
    .assert_eq(&client.view_text(VIEW));

    // Highlighting: the header, then the date with `today`.
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": VIEW } })).unwrap();
    let data: Vec<u64> = tokens["data"].as_array().unwrap().iter().map(|n| n.as_u64().unwrap()).collect();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let type_name = |index: u64| legend["tokenTypes"][index as usize].as_str().unwrap().to_string();
    let modifier_names = |bits: u64| -> Vec<String> {
        let names = legend["tokenModifiers"].as_array().unwrap();
        (0..names.len())
            .filter(|bit| bits & (1 << bit) != 0)
            .map(|bit| names[bit].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!((data[0], data[1], data[2], type_name(data[3])), (0, 0, 18, "agendaStructure".to_string()));
    assert_eq!(
        (data[5], data[6], type_name(data[8]), modifier_names(data[9])),
        (1, 0, "agendaDate".to_string(), vec!["today".to_string()])
    );

    // From a line to its entry.
    let definition = client
        .request(
            "textDocument/definition",
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 12, "character": 20 } }),
        )
        .unwrap();
    assert_eq!(definition["uri"], "file:///org/work.org");
    assert_eq!(definition["range"]["start"], json!({ "line": 3, "character": 0 }));
    let nothing = client
        .request(
            "textDocument/definition",
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } }),
        )
        .unwrap();
    assert_eq!(nothing, Value::Null);

    // The actions on an entry line are commands with the line as context.
    let actions = client
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": VIEW },
                "range": { "start": { "line": 12, "character": 0 }, "end": { "line": 12, "character": 0 } },
                "context": { "diagnostics": [] }
            }),
        )
        .unwrap();
    let kinds: Vec<&str> = actions.as_array().unwrap().iter().map(|action| action["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "org.todo.next",
            "org.todo.previous",
            "org.priority.up",
            "org.priority.down",
            "org.date.later",
            "org.date.earlier",
            "org.clock.in",
            "org.archive.subtree",
            "org.agenda.goto",
            "org.agenda.goto.other"
        ]
    );
    assert_eq!(actions[0]["command"]["arguments"][0]["position"]["line"], 12);
    client.shutdown();
}

#[test]
fn late_at_night_the_agenda_is_still_yesterday() {
    // `org-extend-today-until`: at 02:30 with the day ending at 04:00,
    // today is Sunday, and Wednesday's deadline is three days away.
    let options = json!({
        "clock": { "today": "2026-05-18", "now": "02:30" },
        "org_extend_today_until": 4,
        "org_agenda_span": "day",
    });
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    let requests = client.command("org.agenda.list", "file:///org/work.org", 0);
    assert_eq!(requests[1].params["selection"]["start"], json!({ "line": 1, "character": 0 }));
    let text = client.view_text(VIEW);
    let lines: Vec<&str> = text.lines().take(3).collect();
    assert_eq!(
        lines,
        ["Day-agenda (W20):", "Sunday     17 May 2026", "  work:       In   3 d.:  TODO Call the client"]
    );
    client.shutdown();
}

#[test]
fn moves_through_time_and_changes_span() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", VIEW, 0);
    client.show_view();

    // The editor has the agenda open now. It is told that the text changed.
    // The cursor is moved only once the editor reports the new text: the
    // line is one of that text, not of the old one.
    let requests = client.command("org.agenda.later", VIEW, 0);
    assert_eq!(methods(&requests), ["workspace/textDocumentContent/refresh"]);
    client.received.clear();
    // Fetching the text is not yet showing it.
    assert!(client.view_text(VIEW).starts_with("Week-agenda (W22):\nMonday     25 May 2026 W22\n"));
    client.settle();
    assert_eq!(methods(&client.received), [] as [&str; 0]);
    client.refetch_view();
    client.settle();
    assert_eq!(methods(&client.received), ["window/showDocument"]);
    assert_eq!(client.received[0].params["selection"]["start"], json!({ "line": 1, "character": 0 }));
    // Further changes move nothing.
    client.received.clear();
    client.refetch_view();
    client.settle();
    assert_eq!(methods(&client.received), [] as [&str; 0]);

    client.view_command("org.agenda.earlier", 0);
    let (_, text) = client.view_command("org.agenda.earlier", 0);
    assert!(text.starts_with("Week-agenda (W20):\nMonday     11 May 2026 W20\n"));
    let (requests, text) = client.view_command("org.agenda.today", 0);
    assert!(text.starts_with("Week-agenda (W21):\n"));
    // Today is the second line again.
    assert_eq!(methods(&requests), ["workspace/textDocumentContent/refresh", "window/showDocument"]);
    assert_eq!(requests[1].params["selection"]["start"]["line"], 1);
    // Asked again, the text stays as it is: there is nothing to fetch, and
    // the cursor goes to today at once.
    let requests = client.command("org.agenda.today", VIEW, 5);
    assert_eq!(methods(&requests), ["window/showDocument"]);

    // `org-agenda-later` and `-earlier` keep the cursor on the same day
    // among the days shown (`org-day-cnt`): from Wednesday, or a line under
    // it, to the Wednesday of the next week and back; from the title, where
    // there is no day, to today or else the first day.
    let at_cursor = |requests: &[Request], text: &str| {
        let shown = requests.iter().find(|request| request.method == "window/showDocument").unwrap();
        text.lines().nth(shown.params["selection"]["start"]["line"].as_u64().unwrap() as usize).unwrap().to_string()
    };
    let wednesday = text.lines().position(|line| line.starts_with("Wednesday")).unwrap() as u32;
    assert!(text.lines().nth(wednesday as usize + 1).unwrap().starts_with("  work:"));
    let (requests, later) = client.view_command("org.agenda.later", wednesday + 1);
    assert_eq!(at_cursor(&requests, &later), "Wednesday  27 May 2026");
    let wednesday = later.lines().position(|line| line.starts_with("Wednesday")).unwrap() as u32;
    let (requests, earlier) = client.view_command("org.agenda.earlier", wednesday);
    assert_eq!(at_cursor(&requests, &earlier), "Wednesday  20 May 2026");
    let (requests, later) = client.view_command("org.agenda.later", 0);
    assert_eq!(at_cursor(&requests, &later), "Monday     25 May 2026 W22");
    let (requests, earlier) = client.view_command("org.agenda.earlier", 0);
    assert_eq!(at_cursor(&requests, &earlier), "Monday     18 May 2026 W21");

    // The day view starts from the day under the cursor.
    let lines: Vec<&str> = text.lines().collect();
    let wednesday = lines.iter().position(|line| line.starts_with("Wednesday")).unwrap() as u32;
    let (_, text) = client.view_command("org.agenda.day", wednesday + 1);
    assert_eq!(text, "Day-agenda (W21):\nWednesday  20 May 2026\n  work:       Deadline:   TODO Call the client\n");
    let (requests, text) = client.view_command("org.agenda.month", 1);
    assert!(text.starts_with("Month-agenda (W18-W22):\nFriday      1 May 2026\n"));
    // The cursor stays on the day it was on, far below the one line the
    // day view had.
    assert_eq!(
        text.lines().nth(requests[1].params["selection"]["start"]["line"].as_u64().unwrap() as usize).unwrap(),
        "Wednesday  20 May 2026"
    );
    let (_, text) = client.view_command("org.agenda.later", 0);
    assert!(text.starts_with("Month-agenda (W23-W27):\nMonday      1 June 2026 W23\n"));

    client.command("org.agenda.todos", VIEW, 0);
    expect![[r#"
        Global list of TODO items of type: ALL
          work:       TODO [#A] Write report                                    :office:
          work:       TODO Call the client
    "#]]
    .assert_eq(&client.view_text(VIEW));
    let error = client.request("workspace/executeCommand", json!({ "command": "org.agenda.later" })).unwrap_err();
    assert_eq!(error, "The TODO list has no dates to move through");
    client.shutdown();
}

#[test]
fn changes_an_entry_from_the_agenda() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.todos", VIEW, 0);

    // Line 2 is "TODO Call the client".
    let requests = client.command("org.todo.next", VIEW, 2);
    assert_eq!(methods(&requests), ["workspace/applyEdit"]);
    let (uri, edits) = edits_of(&requests[0]);
    assert_eq!(uri, "file:///org/work.org");
    assert_eq!(requests[0].params["edit"]["documentChanges"][0]["textDocument"]["version"], 1);
    // Only the keyword changes, so the cursor in the file stays put.
    assert_eq!(
        edits,
        [
            json!({ "range": { "start": { "line": 3, "character": 2 }, "end": { "line": 3, "character": 6 } }, "newText": "DONE" })
        ]
    );

    // The editor applies the edit; the entry's line shows the new state
    // where it is until the agenda is built again
    // (`org-agenda-change-all-lines`).
    client.received.clear();
    let changed = apply(WORK, &edits);
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 2 }, "contentChanges": [{ "text": changed }] }),
    );
    client.settle();
    assert_eq!(methods(&client.received), ["workspace/textDocumentContent/refresh"]);
    expect![[r#"
        Global list of TODO items of type: ALL
          work:       TODO [#A] Write report                                    :office:
          work:       DONE Call the client
    "#]]
    .assert_eq(&client.view_text(VIEW));

    // The same command in the Org file itself.
    // Org also puts the tags back in their column.
    let requests = client.command("org.todo.previous", "file:///org/work.org", 1);
    let (_, edits) = edits_of(&requests[0]);
    let headline = apply(&changed, &edits).lines().nth(1).unwrap().to_string();
    assert_eq!(headline, format!("* [#A] Write report{}:office:", " ".repeat(50)));

    // Go to the entry of a line.
    let requests = client.command("org.agenda.goto", VIEW, 1);
    assert_eq!(methods(&requests), ["window/showDocument"]);
    assert_eq!(requests[0].params["uri"], "file:///org/work.org");
    assert_eq!(requests[0].params["selection"]["start"], json!({ "line": 1, "character": 0 }));
    assert!(requests[0].params.get("orgOtherWindow").is_none());
    // TAB: in another window, which the editors of this project read.
    let requests = client.command("org.agenda.goto.other", VIEW, 1);
    assert_eq!(requests[0].params["uri"], "file:///org/work.org");
    assert_eq!(requests[0].params["orgOtherWindow"], true);

    let error = client
        .request(
            "workspace/executeCommand",
            json!({ "command": "org.agenda.goto", "arguments": [{ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } }] }),
        )
        .unwrap_err();
    assert_eq!(error, "Command not allowed in this line");
    client.shutdown();
}

#[test]
fn the_dispatcher_asks_which_view() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    // Emacs's menu: a view by its key.
    let at = json!({ "textDocument": { "uri": "file:///org/work.org" }, "position": { "line": 0, "character": 0 } });
    let run = |client: &mut Client, extra: Value| {
        let mut context = at.clone();
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": "org.agenda.dispatch", "arguments": [context] }))
    };
    let asked = run(&mut client, json!({})).unwrap();
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(asked["input"]["prompt"], "Press key for agenda command");
    assert_eq!(
        asked["input"]["choices"],
        json!([
            { "key": "a", "label": "Agenda for the current week or day" },
            { "key": "t", "label": "List of all TODO entries" },
            { "key": "T", "label": "Entries with special TODO kwd" },
            { "key": "m", "label": "Match a TAGS/PROP/TODO query" },
            { "key": "M", "label": "Like m, but only TODO entries" },
            { "key": "s", "label": "Search for keywords" },
            { "key": "S", "label": "Like s, but only TODO entries" },
            { "key": "#", "label": "List stuck projects" }
        ])
    );
    client.received.clear();
    assert_eq!(run(&mut client, json!({ "input": "#" })), Ok(Value::Null));
    client.settle();
    assert!(client.view_text(VIEW).starts_with("List of stuck projects: "));
    client.received.clear();
    assert_eq!(run(&mut client, json!({ "input": "t" })), Ok(Value::Null));
    client.settle();
    assert!(client.view_text(VIEW).starts_with("Global list of TODO items"));
    assert_eq!(run(&mut client, json!({ "input": "x" })), Err("No agenda command for this key".to_string()));
    // Asked with no document, as from a key with no file open.
    let answer = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.agenda.dispatch", "arguments": [{ "input": "a" }] }),
    );
    assert_eq!(answer, Ok(Value::Null));
    client.shutdown();
}

/// `org-search-view` (`s`): the entries with the words asked for, and
/// `[` to ask again for one more.
#[test]
fn searches_the_files() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let asked = run(&mut client, "org.agenda.dispatch", json!({ "input": "s" })).unwrap();
    assert_eq!(asked["input"]["kind"], "text");
    assert_eq!(asked["input"]["prompt"], "Phrase or [+-]Word/{Regexp} ...");
    assert_eq!(asked["input"]["context"], json!({ "keys": "s", "ask": "search" }));
    let answer = json!({ "keys": "s", "ask": "search", "input": "+todo -{rep.rt}" });
    assert_eq!(run(&mut client, "org.agenda.dispatch", answer), Ok(Value::Null));
    let text = client.view_text(VIEW);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Search words: +todo -{rep.rt}", "{text}");
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[1].contains("TODO Call"), "{text}");
    let asked = run(&mut client, "org.agenda.query.subtract", json!({})).unwrap();
    assert_eq!(asked["input"]["value"], "+todo -{rep.rt} -");
    assert_eq!(
        run(&mut client, "org.agenda.query.subtract", json!({ "input": "+todo -{rep.rt} -call" })),
        Ok(Value::Null)
    );
    assert_eq!(client.view_text(VIEW), "Search words: +todo -{rep.rt} -call\n");
    let error =
        run(&mut client, "org.agenda.dispatch", json!({ "keys": "s", "ask": "search", "input": "{[}" })).unwrap_err();
    assert!(error.starts_with("Invalid regexp"), "{error}");
    client.shutdown();
}

/// The agenda's filters: `/` asks for a filter string, `\` for a tag by
/// key, `=` for a regexp, `<` keeps the line's category, and `|` removes
/// them all. Each says what filters there are.
#[test]
fn filters_the_agenda() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    client.open("file:///org/home.org", HOME);
    let run = |client: &mut Client, command: &str, line: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.dispatch", 0, json!({ "input": "t" })).unwrap();
    let all = client.view_text(VIEW);
    assert!(all.contains("Water plants") && all.contains("Write report"), "{all}");
    let asked = run(&mut client, "org.agenda.filter", 0, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Filter [+cat-tag<0:10-/regexp/]");
    let completions = asked["input"]["completions"].as_array().unwrap();
    assert!(completions.contains(&json!("office")) && completions.contains(&json!("work")), "{completions:?}");
    let done = run(&mut client, "org.agenda.filter", 0, json!({ "input": "+office" })).unwrap();
    assert_eq!(done["message"], "Agenda filters: +office");
    let text = client.view_text(VIEW);
    assert!(text.contains("Write report") && !text.contains("Water plants"), "{text}");
    // `|` shows every line again.
    let done = run(&mut client, "org.agenda.filter.remove", 0, json!({})).unwrap();
    assert_eq!(done["message"], "All agenda filters removed");
    assert_eq!(client.view_text(VIEW), all);
    // `\` with `-` excludes, then `TAB` asks for the tag by name.
    let asked = run(&mut client, "org.agenda.filter.tag", 0, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Filter[-] by tag");
    let asked = run(&mut client, "org.agenda.filter.tag", 0, json!({ "input": "-", "step": "filter" })).unwrap();
    assert_eq!(asked["input"]["prompt"], "Exclude[+] by tag");
    let asked = run(&mut client, "org.agenda.filter.tag", 0, json!({ "input": "\t", "step": "exclude" })).unwrap();
    assert_eq!(asked["input"]["context"], json!({ "step": "tag", "answers": "-" }));
    run(&mut client, "org.agenda.filter.tag", 0, json!({ "input": "office", "step": "tag", "answers": "-" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(!text.contains("Write report") && text.contains("Water plants"), "{text}");
    run(&mut client, "org.agenda.filter.tag", 0, json!({ "input": "\\", "step": "filter" })).unwrap();
    assert_eq!(client.view_text(VIEW), all);
    // `=` narrows to a regexp; again removes it.
    let asked = run(&mut client, "org.agenda.filter.regexp", 0, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Narrow to entries matching regexp");
    run(&mut client, "org.agenda.filter.regexp", 0, json!({ "input": "plant" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(text.contains("Water plants") && !text.contains("Write report") && !text.contains("Call"), "{text}");
    let done = run(&mut client, "org.agenda.filter.regexp", 0, json!({})).unwrap();
    assert_eq!(done["message"], "Regexp filter removed");
    // `<` keeps the category of the cursor's line.
    let line = all.lines().position(|line| line.contains("Write report")).unwrap() as u32;
    let done = run(&mut client, "org.agenda.filter.category", line, json!({})).unwrap();
    assert_eq!(done["message"], "Agenda filters: [+work]");
    let text = client.view_text(VIEW);
    assert!(text.contains("Write report") && !text.contains("Water plants"), "{text}");
    // A new view starts without filters.
    run(&mut client, "org.agenda.dispatch", 0, json!({ "input": "t" })).unwrap();
    assert_eq!(client.view_text(VIEW), all);
    client.shutdown();
}

/// `org-agenda-persistent-filter`: a new view keeps the filters of the
/// last one.
#[test]
fn keeps_filters_from_view_to_view() {
    let mut options = clock();
    options["org_agenda_persistent_filter"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    client.open("file:///org/home.org", HOME);
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.dispatch", json!({ "input": "t" })).unwrap();
    run(&mut client, "org.agenda.filter", json!({ "input": "+office" })).unwrap();
    run(&mut client, "org.agenda.dispatch", json!({ "input": "t" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(text.contains("Write report") && !text.contains("Water plants"), "{text}");
    // And the agenda of days, another view, too.
    run(&mut client, "org.agenda.dispatch", json!({ "input": "a" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(!text.contains("Water plants"), "{text}");
    let done = run(&mut client, "org.agenda.filter.remove", json!({})).unwrap();
    assert_eq!(done["message"], "All agenda filters removed");
    client.shutdown();
}

/// `E` (`org-agenda-entry-text-mode`): the text of each entry under its
/// line, at most as many lines as a count says; filtering turns it off,
/// and a filtered view does not take it.
#[test]
fn shows_entry_text() {
    let mut client = Client::editor(clock(), None);
    client.open(
        "file:///org/notes.org",
        "* TODO First :office:\n:PROPERTIES:\n:ID: 1\n:END:\n  One.\n  Two.\n  Three.\n* TODO Second\n",
    );
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.dispatch", json!({ "input": "t" })).unwrap();
    let plain = client.view_text(VIEW);
    client.received.clear();
    run(&mut client, "org.agenda.entry.text", json!({})).unwrap();
    let text = client.view_text(VIEW);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[2..5], ["    > One.", "    > Two.", "    > Three."], "{text}");
    assert!(lines[5].contains("TODO Second"), "{text}");
    // The text's lines belong to the entry: a hover there shows it.
    let hover = client
        .request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 3, "character": 6 } }),
        )
        .unwrap();
    assert!(hover.to_string().contains("First"), "{hover}");
    run(&mut client, "org.agenda.entry.text", json!({ "count": 1 })).unwrap();
    let text = client.view_text(VIEW);
    assert_eq!(text.lines().filter(|line| line.starts_with("    >")).count(), 1, "{text}");
    // A tag filter turns it off, and while it filters `E` refuses.
    run(&mut client, "org.agenda.filter", json!({ "input": "+office" })).unwrap();
    assert!(!client.view_text(VIEW).contains("    >"));
    let error = run(&mut client, "org.agenda.entry.text", json!({})).unwrap_err();
    assert_eq!(error, "Can't show entry text in filtered views");
    run(&mut client, "org.agenda.filter.remove", json!({})).unwrap();
    assert_eq!(client.view_text(VIEW), plain);
    client.shutdown();
}

/// `F` (`org-agenda-follow-mode`): the entry of the cursor's line shows in
/// another window, the agenda keeping the focus, at once and then each
/// time the client says the cursor moved to another line.
#[test]
fn follows_the_cursor() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    let at = |line: u32| json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    client.request("workspace/executeCommand", json!({ "command": "org.agenda.todos", "arguments": [at(0)] })).unwrap();
    client.settle();
    let text = client.view_text(VIEW);
    let line = text.lines().position(|line| line.contains("Write report")).unwrap() as u32;
    let shown = |client: &mut Client| -> Vec<Value> {
        let shown = client
            .received
            .iter()
            .filter(|request| request.method == "window/showDocument")
            .map(|request| request.params.clone())
            .collect();
        client.received.clear();
        shown
    };
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.follow", "arguments": [at(line)] }))
        .unwrap();
    client.settle();
    let first = shown(&mut client);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["uri"], "file:///org/work.org");
    assert_eq!(first[0]["takeFocus"], false);
    assert_eq!(first[0]["orgOtherWindow"], true);
    assert_eq!(first[0]["selection"]["start"]["line"], 1);
    client.notify("org-lsp/agendaCursor", at(line + 1));
    client.settle();
    let next = shown(&mut client);
    assert_eq!(next.len(), 1, "{next:?}");
    assert_eq!(next[0]["selection"]["start"]["line"], 3);
    // Not for the header, and not once it is off.
    client.notify("org-lsp/agendaCursor", at(0));
    client.settle();
    assert!(shown(&mut client).is_empty());
    client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.follow", "arguments": [at(line)] }))
        .unwrap();
    client.settle();
    client.notify("org-lsp/agendaCursor", at(line + 1));
    client.settle();
    assert!(shown(&mut client).is_empty());
    client.shutdown();
}

/// Bulk marks (`m`, `u`, `U`, `*`, `%`) show as `>` at the start of their
/// lines; `B` asks for an action and runs it on every marked entry, in one
/// edit a file.
#[test]
fn marks_entries_and_acts_on_them() {
    let mut client = Client::editor(clock(), None);
    let mut work = WORK.to_string();
    client.open("file:///org/work.org", WORK);
    let run = |client: &mut Client, command: &str, line: usize, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.todos", 0, json!({})).unwrap();
    let text = client.show_view();
    let line_of = |text: &str, needle: &str| text.lines().position(|line| line.contains(needle)).unwrap();
    let write = line_of(&text, "Write report");
    let call = line_of(&text, "TODO Call");
    // `m` marks the line, and the cursor goes to the next entry.
    let done = run(&mut client, "org.agenda.bulk.mark", write, json!({})).unwrap();
    assert_eq!(done["message"], "1 entries marked for bulk action");
    let marked = client.refetch_view();
    client.settle();
    assert!(marked.lines().nth(write).unwrap().starts_with("> "), "{marked}");
    assert_eq!(marked.lines().nth(write).unwrap().len(), text.lines().nth(write).unwrap().len());
    let shown = client.received.iter().rev().find(|request| request.method == "window/showDocument");
    assert_eq!(shown.map(|request| request.params["selection"]["start"]["line"].clone()), Some(json!(call)));
    // `u` takes it away, `U` all of them.
    let done = run(&mut client, "org.agenda.bulk.unmark", write, json!({})).unwrap();
    assert_eq!(done["message"], "0 entries left marked for bulk action");
    assert_eq!(client.view_text(VIEW), text);
    run(&mut client, "org.agenda.bulk.mark.all", 0, json!({})).unwrap();
    assert_eq!(client.view_text(VIEW).lines().filter(|line| line.starts_with("> ")).count(), 2);
    run(&mut client, "org.agenda.bulk.unmark.all", 0, json!({})).unwrap();
    assert_eq!(client.view_text(VIEW), text);
    // `%`: those whose text matches.
    let asked = run(&mut client, "org.agenda.bulk.mark.regexp", 0, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Mark entries matching regexp");
    run(&mut client, "org.agenda.bulk.mark.regexp", 0, json!({ "input": "Call" })).unwrap();
    let marked = client.view_text(VIEW);
    assert!(
        marked.lines().nth(call).unwrap().starts_with("> ") && !marked.lines().nth(write).unwrap().starts_with("> ")
    );
    run(&mut client, "org.agenda.bulk.mark", write, json!({})).unwrap();
    // `B`: the menu, then the state, then one edit for the file.
    let asked = run(&mut client, "org.agenda.bulk.action", write, json!({})).unwrap();
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(asked["input"]["prompt"], "Bulk (don't [p]ersist marks)");
    let asked = run(&mut client, "org.agenda.bulk.action", write, json!({ "step": "action", "input": "p" })).unwrap();
    assert_eq!(asked["input"]["prompt"], "Bulk ([p]ersist marks)");
    let context = asked["input"]["context"].clone();
    let asked = run(
        &mut client,
        "org.agenda.bulk.action",
        write,
        json!({ "step": "action", "input": "t", "answers": context["answers"] }),
    )
    .unwrap();
    assert_eq!(asked["input"]["prompt"], "Todo state");
    assert_eq!(asked["input"]["completions"], json!(["TODO", "DONE"]));
    let done = run(
        &mut client,
        "org.agenda.bulk.action",
        write,
        json!({ "step": "t", "input": "DONE", "answers": asked["input"]["context"]["answers"] }),
    )
    .unwrap();
    assert_eq!(done["message"], "Acted on 2 entries (kept marked)");
    let edits: Vec<&Request> =
        client.received.iter().filter(|request| request.method == "workspace/applyEdit").collect();
    assert_eq!(edits.len(), 1);
    let (_, changes) = edits_of(edits[0]);
    work = apply(&work, &changes);
    assert!(work.contains("* DONE [#A] Write report") && work.contains("* DONE Call"), "{work}");
    client.shutdown();
}

/// Clocking in and out, with the TODO states the clock switches to, as
/// Emacs leaves the file: `tests/clock/cases.json`
/// (`scripts/clock_reference.py`).
#[test]
fn clocking_matches_emacs() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/clock/cases.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut failures = String::new();
    for (index, case) in cases.iter().enumerate() {
        let (today, now) = case["clock"].as_str().unwrap().split_once(' ').unwrap();
        let mut options = case.get("options").cloned().unwrap_or_else(|| json!({}));
        options["clock"] = json!({ "today": today, "now": now });
        let mut client = Client::editor(options, None);
        const URI: &str = "file:///org/clock.org";
        let mut text = case["text"].as_str().unwrap().to_string();
        client.open(URI, &text);
        let mut result = Ok(());
        let mut message = Value::Null;
        for step in case["steps"].as_array().unwrap() {
            let step: Vec<&str> = step.as_array().unwrap().iter().map(|part| part.as_str().unwrap()).collect();
            // `org-clock-display`, with a range picked when one is given.
            if step[0] == "display" {
                let mut context = json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } });
                if let Some(range) = step.get(1) {
                    context["count"] = json!(16);
                    context["input"] = json!(range);
                }
                let shown = client.request(
                    "workspace/executeCommand",
                    json!({ "command": "org.clock.display", "arguments": [context] }),
                );
                client.settle();
                message = shown.map(|value| value["message"].clone()).unwrap_or(Value::Null);
                continue;
            }
            let line = match step.get(1) {
                Some(needle) => text.lines().position(|line| line.starts_with('*') && line.contains(needle)).unwrap(),
                None => 0,
            };
            let command = format!("org.clock.{}", step[0]);
            let context = json!({ "textDocument": { "uri": URI }, "position": { "line": line, "character": 0 } });
            client.received.clear();
            let answer =
                client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
            client.settle();
            if let Err(error) = answer {
                result = Err(error);
                break;
            }
            for request in std::mem::take(&mut client.received) {
                if request.method == "workspace/applyEdit" {
                    let (_, edits) = edits_of(&request);
                    text = apply(&text, &edits);
                    client.file_version += 1;
                    client.notify(
                        "textDocument/didChange",
                        json!({ "textDocument": { "uri": URI, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
                    );
                    client.settle();
                }
            }
        }
        let expected = case["expected"].as_str().unwrap();
        let mut same = if expected.starts_with("ERROR") { result.is_err() } else { result.is_ok() && text == expected };
        // The times shown after the headlines, and what is said.
        if let Some(display) = case.get("display") {
            let range = json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 1000, "character": 0 } });
            let hints = client
                .request("textDocument/inlayHint", json!({ "textDocument": { "uri": URI }, "range": range }))
                .unwrap();
            let shown: Vec<Value> = hints
                .as_array()
                .unwrap()
                .iter()
                .map(|hint| {
                    json!([
                        hint["position"]["line"],
                        hint["label"].as_str().unwrap().trim().trim_start_matches('·').trim()
                    ])
                })
                .collect();
            if shown != *display.as_array().unwrap() || message != case["message"] {
                same = false;
                failures.push_str(&format!(
                    "\ncase {index}: shown {shown:?} {message}\n  emacs {display} {}\n",
                    case["message"]
                ));
            }
        }
        if !same {
            failures.push_str(&format!(
                "\ncase {index}: {:?} {result:?}\n--- emacs\n{expected}\n--- org-lsp\n{text}\n",
                case["steps"]
            ));
        }
        client.shutdown();
    }
    assert!(failures.is_empty(), "{failures}");
}

/// `org-agenda-custom-commands`: a group of commands under a prefix key,
/// a block agenda whose agenda block moves on its own (`f`), and the
/// built-in tags search (`m`).
#[test]
fn runs_custom_agenda_commands() {
    let mut options = clock();
    options["org_agenda_custom_commands"] = json!([
        { "key": "x", "description": "Mine" },
        { "key": "xb", "description": "Day and office", "blocks": [
            { "type": "agenda", "settings": { "org_agenda_span": "day" } },
            { "type": "tags", "match": "office", "header": "At the office" }
        ] }
    ]);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let asked = run(&mut client, "org.agenda.dispatch", json!({})).unwrap();
    let keys: Vec<&str> =
        asked["input"]["choices"].as_array().unwrap().iter().map(|choice| choice["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["a", "t", "T", "m", "M", "s", "S", "#", "x"]);
    assert_eq!(asked["input"]["choices"][8]["label"], "+Mine");
    let asked = run(&mut client, "org.agenda.dispatch", json!({ "input": "x" })).unwrap();
    assert_eq!(asked["input"]["choices"], json!([{ "key": "b", "label": "Day and office" }]));
    assert_eq!(asked["input"]["context"], json!({ "keys": "x" }));
    assert_eq!(run(&mut client, "org.agenda.dispatch", json!({ "keys": "x", "input": "b" })), Ok(Value::Null));
    let text = client.view_text(VIEW);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Day-agenda (W21):");
    assert_eq!(lines[1], "Monday     18 May 2026 W21");
    let separator = lines.iter().position(|line| line.starts_with("====")).unwrap();
    // No blank line above the separator, unlike Emacs.
    assert_ne!(lines[separator - 1], "");
    assert_eq!(lines[separator + 1], "At the office");
    assert!(lines[separator + 2].contains("Write report"), "{text}");

    // `f` on the agenda block moves it a day; the other block stays.
    run(&mut client, "org.agenda.later", json!({ "position": { "line": 1, "character": 0 } })).unwrap();
    let text = client.view_text(VIEW);
    assert_eq!(text.lines().nth(1), Some("Tuesday    19 May 2026"));
    assert!(text.contains("At the office"));
    let on_tags = text.lines().position(|line| line == "At the office").unwrap() as u32;
    let refused = run(&mut client, "org.agenda.later", json!({ "position": { "line": on_tags, "character": 0 } }));
    assert_eq!(refused, Err("This block has no dates to move through".to_string()));
    // Rebuilding keeps the moved block where it is.
    run(&mut client, "org.agenda.redo", json!({})).unwrap();
    assert_eq!(client.view_text(VIEW).lines().nth(1), Some("Tuesday    19 May 2026"));

    // `m`: a match string, then the tags view.
    let asked = run(&mut client, "org.agenda.dispatch", json!({ "input": "m" })).unwrap();
    assert_eq!((asked["input"]["kind"].as_str(), asked["input"]["prompt"].as_str()), (Some("text"), Some("Match")));
    let context = asked["input"]["context"].clone();
    assert_eq!(context, json!({ "keys": "m", "ask": "match" }));
    run(&mut client, "org.agenda.dispatch", json!({ "keys": "m", "ask": "match", "input": "office" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(text.starts_with("Headlines with TAGS match: office\n"), "{text}");
    assert!(text.contains("Write report"));
    client.shutdown();
}

/// `T` in the agenda menu: `org-todo-list` with `C-u`, the entries with
/// the keywords asked for (`KWD1|KWD2`), every open one for none.
#[test]
fn lists_the_entries_with_the_keywords_asked_for() {
    let mut client = Client::editor(clock(), None);
    client.open(
        "file:///org/home.org",
        "#+TODO: TODO WAIT | DONE\n* TODO Water plants\n* WAIT Hear back\n* DONE Buy milk\n",
    );
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let asked = run(&mut client, "org.agenda.dispatch", json!({ "input": "T" })).unwrap();
    assert_eq!(
        (asked["input"]["kind"].as_str(), asked["input"]["prompt"].as_str()),
        (Some("text"), Some("Keyword (or KWD1|KWD2|...)"))
    );
    assert_eq!(asked["input"]["context"], json!({ "keys": "T", "ask": "keyword" }));
    run(&mut client, "org.agenda.dispatch", json!({ "keys": "T", "ask": "keyword", "input": "WAIT" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(text.starts_with("Global list of TODO items of type: WAIT\n"), "{text}");
    assert!(text.contains("Hear back") && !text.contains("Water plants"), "{text}");
    run(&mut client, "org.agenda.dispatch", json!({ "keys": "T", "ask": "keyword", "input": "TODO|WAIT" })).unwrap();
    let text = client.view_text(VIEW);
    assert!(text.contains("Hear back") && text.contains("Water plants"), "{text}");
    // `r` builds the same list again.
    run(&mut client, "org.agenda.redo", json!({})).unwrap();
    assert_eq!(client.view_text(VIEW), text);
    run(&mut client, "org.agenda.dispatch", json!({ "keys": "T", "ask": "keyword", "input": "" })).unwrap();
    assert!(client.view_text(VIEW).starts_with("Global list of TODO items of type: ALL\n"));
    client.shutdown();
}

/// `#+SETUPFILE:`: the TODO keywords and other settings of the setup
/// file count as the document's own, in the file open and in the agenda
/// files read from disk, and follow a change of the `#+SETUPFILE:` line.
#[test]
fn reads_the_settings_of_setup_files() {
    let directory = std::env::temp_dir().join(format!("org-lsp-setupfile-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("setup.org"),
        "#+TODO: FOO | BAR\n#+FILETAGS: :shared:\n#+STARTUP: overview\n#+LINK: gh https://github.com/%s\n",
    )
    .unwrap();
    std::fs::write(directory.join("other.org"), "#+SETUPFILE: setup.org\n* FOO From disk\n").unwrap();
    let mut options = clock();
    options["org_agenda_files"] = json!([directory.join("other.org").display().to_string()]);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", directory.join("notes.org").display());
    let mut text = "#+SETUPFILE: setup.org\n* item\n".to_string();
    client.open(&uri, &text);
    client.settle();
    // `#+STARTUP: overview` of the setup file: the subtree opens folded.
    text = "#+SETUPFILE: setup.org\n* item\nbody\n".to_string();
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    let folds = client.request("org-lsp/startupFolds", json!({ "textDocument": { "uri": uri } })).unwrap();
    assert_eq!(folds["folds"][0]["startLine"], 1, "{folds}");
    client.edit("org.todo.next", &uri, (1, 0), json!({}), &mut text);
    assert_eq!(text, "#+SETUPFILE: setup.org\n* FOO item\nbody\n");
    // Its `#+LINK:` abbreviation, in the document link of `[[gh:x]]`.
    text.push_str("[[gh:org-lsp]]\n");
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    let links = client.request("textDocument/documentLink", json!({ "textDocument": { "uri": uri } })).unwrap();
    assert!(links.to_string().contains("https://github.com/org-lsp"), "{links}");
    // Followed as the URL it stands for, and not a fuzzy link to lint.
    let said = client
        .notifications
        .iter()
        .rev()
        .find(|notification| {
            notification.method == "textDocument/publishDiagnostics" && notification.params["uri"] == uri
        })
        .map(|notification| notification.params["diagnostics"].to_string())
        .unwrap_or_default();
    assert!(!said.contains("fuzzy"), "{said}");
    client.received.clear();
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 3, "character": 4 } });
    client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] })).unwrap();
    client.settle();
    let shown = client.received.iter().rev().find(|request| request.method == "window/showDocument");
    assert_eq!(shown.expect("a document shown").params["uri"], "https://github.com/org-lsp");
    // The agenda file's entry is a TODO entry with the setup file's tag.
    let asked = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.agenda.dispatch", "arguments": [{ "input": "m" }] }),
    );
    assert!(asked.is_ok());
    client.request(
        "workspace/executeCommand",
        json!({ "command": "org.agenda.dispatch", "arguments": [{ "keys": "m", "ask": "match", "input": "shared/FOO" }] }),
    )
    .unwrap();
    client.settle();
    let view = client.view_text(VIEW);
    assert!(view.contains("From disk"), "{view}");
    // Without the setup file, `TODO` again.
    text = "* item\n".to_string();
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    client.edit("org.todo.next", &uri, (0, 0), json!({}), &mut text);
    assert_eq!(text, "* TODO item\n");
    client.shutdown();
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Moving an agenda block below others keeps the cursor in that block,
/// and `agenda_hide_empty_blocks` leaves out the blocks with nothing to show.
#[test]
fn moves_a_lower_block_and_hides_empty_ones() {
    let mut options = clock();
    options["agenda_hide_empty_blocks"] = json!(true);
    options["org_agenda_custom_commands"] = json!([
        { "key": "o", "description": "Office, then the day", "blocks": [
            { "type": "tags", "match": "nowhere", "header": "Nothing here" },
            { "type": "tags", "match": "office", "header": "At the office" },
            { "type": "agenda", "settings": { "org_agenda_span": "day" } }
        ] }
    ]);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    let result = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.agenda.dispatch", "arguments": [{ "input": "o" }] }),
    );
    assert_eq!(result, Ok(Value::Null));
    client.settle();
    let text = client.refetch_view();
    client.settle();
    assert!(!text.contains("Nothing here"), "{text}");
    assert!(text.starts_with("At the office\n"), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    let monday = lines.iter().position(|line| line.starts_with("Monday")).unwrap() as u32;

    let cursor = |requests: &[Request], text: &str| {
        let shown = requests.iter().find(|request| request.method == "window/showDocument").unwrap();
        let line = shown.params["selection"]["start"]["line"].as_u64().unwrap() as usize;
        text.lines().nth(line).unwrap().to_string()
    };
    let (requests, text) = client.view_command("org.agenda.later", monday);
    assert_eq!(cursor(&requests, &text), "Tuesday    19 May 2026");
    let tuesday = text.lines().position(|line| line.starts_with("Tuesday")).unwrap() as u32;
    let (requests, text) = client.view_command("org.agenda.week", tuesday);
    assert_eq!(cursor(&requests, &text), "Tuesday    19 May 2026");
    let (requests, text) = client.view_command("org.agenda.today", tuesday);
    assert_eq!(cursor(&requests, &text), "Monday     18 May 2026 W21");
    client.shutdown();
}

/// `org-clock-notify-once-if-expired`: clocking into an entry whose time
/// already passes its effort says so, once.
#[test]
fn says_when_the_clock_passes_the_effort() {
    const URI: &str = "file:///org/overrun.org";
    let text = "* TODO Write\n:PROPERTIES:\n:EFFORT: 0:30\n:END:\n:LOGBOOK:\n\
                CLOCK: [2026-05-17 Sun 09:00]--[2026-05-17 Sun 10:00] =>  1:00\n:END:\n";
    let mut client = Client::editor(clock(), None);
    client.open(URI, text);
    client.notifications.clear();
    let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } });
    client.request("workspace/executeCommand", json!({ "command": "org.clock.in", "arguments": [at] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the clock");
    let clocked = apply(text, &edits_of(edit).1);
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": 2 }, "contentChanges": [{ "text": clocked }] }),
    );
    client.settle();
    std::thread::sleep(std::time::Duration::from_millis(200));
    client.settle();
    let said: Vec<String> = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "window/showMessage")
        .map(|notification| notification.params["message"].as_str().unwrap().to_string())
        .collect();
    assert!(
        said.iter().any(|message| message == "Task \u{2018}Write\u{2019} should be finished by now. (0:30)"),
        "{said:?}"
    );
    client.shutdown();
}

/// `org-clock-rounding-minutes`: a clock starts at the multiple of five
/// minutes nearest now, not after it, and stops at the nearest one;
/// `org-clock-continuously`: the next clock starts when the last stopped.
#[test]
fn rounds_clock_times_and_clocks_continuously() {
    const URI: &str = "file:///org/round.org";
    let ran = |continuously: bool| {
        let mut options = json!({ "clock": { "today": "2026-05-18", "now": "10:33" } });
        options["org_clock_rounding_minutes"] = json!(5);
        options["org_clock_continuously"] = json!(continuously);
        let mut client = Client::editor(options, None);
        let mut text = "* Write
* Other
"
        .to_string();
        client.open(URI, &text);
        let mut version = 1;
        for heading in ["* Write", "* Other"] {
            let line = text.lines().position(|line| line == heading).unwrap();
            let at = json!({ "textDocument": { "uri": URI }, "position": { "line": line, "character": 0 } });
            client.received.clear();
            client
                .request("workspace/executeCommand", json!({ "command": "org.clock.in", "arguments": [at] }))
                .unwrap();
            client.settle();
            let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").unwrap();
            text = apply(&text, &edits_of(edit).1);
            version += 1;
            client.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": URI, "version": version }, "contentChanges": [{ "text": text }] }),
            );
            client.settle();
        }
        client.shutdown();
        text
    };
    assert_eq!(
        ran(false),
        "* Write\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:35] =>  0:05\n:END:\n\
         * Other\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n:END:\n"
    );
    assert_eq!(
        ran(true),
        "* Write\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:35] =>  0:05\n:END:\n\
         * Other\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:35]\n:END:\n"
    );
}

/// `org-clock-in` and its relatives: the `CLOCK:` line in its drawer, the
/// clock's status for the editor (`org-lsp/clock`), switching to another
/// entry, clocking out, cancelling, and a done state stopping the clock.
#[test]
fn clocks_in_and_out() {
    const URI: &str = "file:///org/clock.org";
    let mut text = "* TODO Write\n:PROPERTIES:\n:EFFORT: 1:00\n:END:\n* Other\n".to_string();
    let mut client = Client::editor(clock(), None);
    client.open(URI, &text);
    let mut version = 1;
    // Run a command; apply its edit as the editor would, and return what
    // it said and the clock's last status.
    let mut run = |client: &mut Client, text: &mut String, command: &str, line: u32| {
        client.received.clear();
        client.notifications.clear();
        let at = json!({ "textDocument": { "uri": URI }, "position": { "line": line, "character": 0 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        if let Some(edit) = client.received.iter().find(|request| request.method == "workspace/applyEdit") {
            let (_, edits) = edits_of(edit);
            *text = apply(text, &edits);
            version += 1;
            client.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": URI, "version": version }, "contentChanges": [{ "text": text }] }),
            );
            client.settle();
        }
        let status = client
            .notifications
            .iter()
            .rev()
            .find(|notification| notification.method == "org-lsp/clock")
            .map(|notification| notification.params.clone());
        (result, status)
    };

    let (result, status) = run(&mut client, &mut text, "org.clock.in", 0);
    assert_eq!(result.unwrap()["message"], "Clock starts at [2026-05-18 Mon 10:30] - showing entire task time.");
    assert_eq!(
        text,
        "* TODO Write\n:PROPERTIES:\n:EFFORT: 1:00\n:END:\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n:END:\n* Other\n"
    );
    let status = status.unwrap();
    assert_eq!((status["text"].as_str(), status["minutes"].as_i64()), (Some("[0:00/1:00] (Write)"), Some(0)));
    // Again on the same entry: it goes on.
    let (result, _) = run(&mut client, &mut text, "org.clock.in", 1);
    assert_eq!(result.unwrap()["message"], "Clock continues in \"Write\"");

    // Another entry: the first clock stops, in the same edit.
    let (_, status) = run(&mut client, &mut text, "org.clock.in", 7);
    assert_eq!(
        text,
        "* TODO Write\n:PROPERTIES:\n:EFFORT: 1:00\n:END:\n:LOGBOOK:\n\
         CLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:30] =>  0:00\n:END:\n\
         * Other\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n:END:\n"
    );
    assert_eq!(status.unwrap()["text"], "[0:00] (Other)");
    let (result, status) = run(&mut client, &mut text, "org.clock.out", 0);
    assert_eq!(result.unwrap()["message"], "Clock stopped at [2026-05-18 Mon 10:30] after 0:00");
    assert_eq!(status, Some(Value::Null));
    assert!(
        text.ends_with("* Other\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:30] =>  0:00\n:END:\n")
    );
    let (result, _) = run(&mut client, &mut text, "org.clock.out", 0);
    assert_eq!(result, Err("No active clock".to_string()));

    // Cancelled: the line goes.
    let before = text.clone();
    run(&mut client, &mut text, "org.clock.in", 0).0.unwrap();
    let (result, _) = run(&mut client, &mut text, "org.clock.cancel", 0);
    assert_eq!(result.unwrap()["message"], "Clock canceled");
    assert_eq!(text, before);

    // Going to the clocked entry; and with none, to the last one.
    run(&mut client, &mut text, "org.clock.in", 0).0.unwrap();
    run(&mut client, &mut text, "org.clock.goto", 8).0.unwrap();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").unwrap();
    assert_eq!(shown.params["selection"]["start"], json!({ "line": 0, "character": 0 }));

    // Done: the clock stops with it.
    let (_, status) = run(&mut client, &mut text, "org.todo.next", 0);
    assert_eq!(status, Some(Value::Null));
    assert!(text.starts_with("* DONE Write\n"), "{text}");
    assert!(!text.contains("CLOCK: [2026-05-18 Mon 10:30]\n"), "{text}");
    let (result, _) = run(&mut client, &mut text, "org.clock.goto", 3);
    assert_eq!(result.unwrap()["message"], "No running clock, this is the most recently clocked task");
    client.shutdown();
}

/// `org-clock-in-resume`: clocking into an entry whose clock was left
/// running goes on from when it started, as Emacs does, its line as it
/// is; clocking out closes that line.
#[test]
fn resumes_a_clock_left_running() {
    const URI: &str = "file:///org/resume.org";
    // The clock of `Other` runs; the one of `Write` was left behind.
    let mut text = "* TODO Write\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 09:00]\nCLOCK: [2026-05-17 Sun 09:00]--[2026-05-17 Sun 10:00] =>  1:00\n:END:\n* Other\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:00]\n:END:\n".to_string();
    let mut options = clock();
    options["org_clock_in_resume"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open(URI, &text);
    let run = |client: &mut Client, text: &mut String, command: &str| {
        client.received.clear();
        let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        if let Some(edit) = client.received.iter().find(|request| request.method == "workspace/applyEdit") {
            let (_, edits) = edits_of(edit);
            *text = apply(text, &edits);
            client.file_version += 1;
            client.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": URI, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
            );
            client.settle();
        }
        result
    };
    // No clock runs: the two left running are asked about first
    // (`org-clock-auto-clock-resolution`), the last one first. `Other`
    // stops now, `Write` is left to the clock-in.
    let asked = run_applying(&mut client, URI, &mut text, "org.clock.in", 0, json!({}));
    assert_eq!(asked["input"]["prompt"], "Dangling clock started 30 mins ago [jkKtTgGSscCiq]? ");
    let step = |input: &str, context: &Value| {
        let mut next = context.clone();
        next["input"] = json!(input);
        next
    };
    let asked = run_applying(&mut client, URI, &mut text, "org.clock.in", 0, step("K", &asked["input"]["context"]));
    assert_eq!(asked["input"]["prompt"], "Keep how many minutes (default 30): ");
    let asked = run_applying(&mut client, URI, &mut text, "org.clock.in", 0, step("", &asked["input"]["context"]));
    assert_eq!(asked["input"]["prompt"], "Dangling clock started 90 mins ago [jkKtTgGSscCiq]? ");
    let result = run_applying(&mut client, URI, &mut text, "org.clock.in", 0, step("i", &asked["input"]["context"]));
    assert_eq!(result["message"], "Clock starts at [2026-05-18 Mon 09:00] - showing entire task time.");
    // `Other` stopped; no new line in `Write`.
    assert!(text.contains("CLOCK: [2026-05-18 Mon 10:00]--[2026-05-18 Mon 10:30] =>  0:30\n"), "{text}");
    assert_eq!(text.matches("CLOCK:").count(), 3, "{text}");
    run(&mut client, &mut text, "org.clock.out").unwrap();
    assert!(text.contains("CLOCK: [2026-05-18 Mon 09:00]--[2026-05-18 Mon 10:30] =>  1:30\n"), "{text}");
    assert_eq!(text.matches("CLOCK:").count(), 3, "{text}");
    client.shutdown();
}

/// Clocking in after resolving a clock left running in the same file:
/// both changes go in one edit, as an editor that checks versions takes
/// only one edit for each version of the file.
#[test]
fn clocks_in_after_resolving_in_one_edit() {
    const URI: &str = "file:///org/dangling.org";
    let mut text = "* TODO Left running\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 09:00]\n:END:\n* TODO Other\n".to_string();
    let mut client = Client::editor(clock(), None);
    client.open(URI, &text);
    let asked = run_applying(&mut client, URI, &mut text, "org.clock.in", 4, json!({}));
    assert_eq!(asked["input"]["prompt"], "Dangling clock started 90 mins ago [jkKtTgGSscCiq]? ");
    let mut context = asked["input"]["context"].clone();
    context["input"] = json!("K");
    let asked = run_applying(&mut client, URI, &mut text, "org.clock.in", 4, context);
    assert_eq!(asked["input"]["prompt"], "Keep how many minutes (default 90): ");
    let mut context = asked["input"]["context"].clone();
    context["input"] = json!("");
    let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 4, "character": 0 }, "input": "", "step": context["step"], "answers": context["answers"] });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.clock.in", "arguments": [at] })).unwrap();
    client.settle();
    let edits: Vec<&Request> =
        client.received.iter().filter(|request| request.method == "workspace/applyEdit").collect();
    assert_eq!(edits.len(), 1, "{:?}", client.received);
    assert_eq!(edits[0].params["edit"]["documentChanges"][0]["textDocument"]["version"], json!(client.file_version));
    apply_received(&mut client, URI, &mut text);
    assert_eq!(
        text,
        "* TODO Left running\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 09:00]--[2026-05-18 Mon 10:30] =>  1:30\n:END:\n* TODO Other\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n:END:\n"
    );
    client.shutdown();
}

/// `org-clock-goto-may-find-recent-task` off: with no clock running,
/// `org-clock-goto` finds no entry.
#[test]
fn goes_to_no_recent_task_when_told_not_to() {
    const URI: &str = "file:///org/clock.org";
    let mut text = "* TODO Write\n".to_string();
    let mut options = clock();
    options["org_clock_goto_may_find_recent_task"] = json!(false);
    let mut client = Client::editor(options, None);
    client.open(URI, &text);
    let mut version = 1;
    let mut run = |client: &mut Client, text: &mut String, command: &str| {
        client.received.clear();
        let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        if let Some(edit) = client.received.iter().find(|request| request.method == "workspace/applyEdit") {
            let (_, edits) = edits_of(edit);
            *text = apply(text, &edits);
            version += 1;
            client.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": URI, "version": version }, "contentChanges": [{ "text": text }] }),
            );
            client.settle();
        }
        result
    };
    run(&mut client, &mut text, "org.clock.in").unwrap();
    run(&mut client, &mut text, "org.clock.goto").unwrap();
    run(&mut client, &mut text, "org.clock.out").unwrap();
    assert_eq!(run(&mut client, &mut text, "org.clock.goto").unwrap_err(), "No active or recent clock task");
    client.shutdown();
}

/// The agenda: the clocked entry's line highlighted; `l` and `R`.
#[test]
fn shows_the_clock_in_the_agenda() {
    const URI: &str = "file:///org/work.org";
    let text = "* TODO Write\nSCHEDULED: <2026-05-18 Mon>\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 09:00]--[2026-05-18 Mon 09:30] =>  0:30\nCLOCK: [2026-05-18 Mon 10:00]\n:END:\n";
    let mut client = Client::editor(clock(), None);
    client.open(URI, text);
    let run = |client: &mut Client, command: &str| {
        let at = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.list").unwrap();
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": VIEW } })).unwrap();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let bit = legend["tokenModifiers"].as_array().unwrap().iter().position(|name| name == "clocking").unwrap();
    let data = tokens["data"].as_array().unwrap();
    assert!(data.chunks(5).any(|token| token[4].as_u64().unwrap() & (1 << bit) != 0), "a token is marked clocking");

    assert_eq!(run(&mut client, "org.agenda.log").unwrap()["message"], "Log mode is on");
    let view = client.view_text(VIEW);
    assert!(view.contains("Clocked:   (0:30) TODO Write"), "{view}");
    assert!(view.contains("Clocked:   (-) TODO Write"), "{view}");
    assert_eq!(run(&mut client, "org.agenda.clockreport").unwrap()["message"], "Clocktable mode is on");
    let view = client.view_text(VIEW);
    assert!(view.contains("| work.org | *File time*      | *0:30* |"), "{view}");
    assert!(view.contains("| Write            | 0:30   |"), "the links show as their descriptions: {view}");
    client.shutdown();
}

/// Clocking in and out from the agenda moves its highlight there: the
/// client is asked for the tokens again, and told the lines to highlight
/// from edge to edge (`org-lsp/lineHighlights`) once it shows the text.
#[test]
fn moves_the_clock_highlight_in_the_agenda() {
    const URI: &str = "file:///org/work.org";
    let mut text = "* TODO Write\nSCHEDULED: <2026-05-18 Mon>\n* TODO Read\nSCHEDULED: <2026-05-18 Mon>\n".to_string();
    let capabilities = json!({
        "workspace": {
            "textDocumentContent": { "dynamicRegistration": true },
            "workspaceEdit": { "documentChanges": true },
            "semanticTokens": { "refreshSupport": true }
        },
        "window": { "showDocument": { "support": true } },
        "general": { "positionEncodings": ["utf-8"] },
        "experimental": { "orgLineHighlights": true }
    });
    let mut client = Client::start(capabilities, clock(), None);
    client.open(URI, &text);
    client.command("org.agenda.list", URI, 0);
    let view = client.show_view();
    client.settle();
    let highlights = |client: &mut Client| -> Vec<Value> {
        std::mem::take(&mut client.notifications)
            .into_iter()
            .filter(|notification| notification.method == "org-lsp/lineHighlights")
            .map(|notification| notification.params)
            .collect()
    };
    assert_eq!(highlights(&mut client), [json!({ "uri": VIEW, "lines": [] })]);
    let line = view.lines().position(|line| line.contains("TODO Read")).unwrap() as u32;
    let requests = client.edit("org.clock.in", VIEW, (line, 0), json!({}), &mut text);
    assert!(text.contains("CLOCK: [2026-05-18 Mon 10:30]"), "{text}");
    assert!(methods(&requests).contains(&"workspace/semanticTokens/refresh"), "{:?}", methods(&requests));
    assert_eq!(
        highlights(&mut client),
        [json!({ "uri": VIEW, "lines": [{ "line": line, "highlight": "agendaClocking" }] })]
    );
    client.edit("org.clock.out", VIEW, (line, 0), json!({}), &mut text);
    assert_eq!(highlights(&mut client), [json!({ "uri": VIEW, "lines": [] })]);
    client.shutdown();
}

/// An agenda written to a file, for clients without virtual documents, is
/// highlighted with the agenda's tokens once the client opens it.
#[test]
fn highlights_the_agenda_file() {
    let mut options = clock();
    options["virtual_documents"] = json!(false);
    let capabilities = json!({ "window": { "showDocument": { "support": true } } });
    let mut client = Client::start(capabilities, options, None);
    const WORK_URI: &str = "file:///org/work.org";
    client.open(WORK_URI, WORK);
    let context = json!({ "textDocument": { "uri": WORK_URI }, "position": { "line": 1, "character": 0 } });
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.list", "arguments": [context] }))
        .unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    let agenda = shown.params["uri"].as_str().unwrap().to_string();
    let text = std::fs::read_to_string(agenda.trim_start_matches("file://")).unwrap();
    client.open_as(&agenda, "org-agenda", &text);
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": agenda } })).unwrap();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let structure = legend["tokenTypes"].as_array().unwrap().iter().position(|name| name == "agendaStructure").unwrap();
    let data = tokens["data"].as_array().unwrap();
    assert!(data.chunks(5).any(|token| token[3].as_u64() == Some(structure as u64)), "agenda tokens: {data:?}");
    // Read-only, so that editors do not let it be edited; the server
    // writes it again all the same.
    let path = agenda.trim_start_matches("file://");
    assert!(std::fs::metadata(path).unwrap().permissions().readonly());
    let at = json!({ "textDocument": { "uri": agenda }, "position": { "line": 0, "character": 0 } });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.agenda.day", "arguments": [at] })).unwrap();
    client.settle();
    let errors = client.received.iter().filter(|message| message.method == "window/showMessage").collect::<Vec<_>>();
    assert!(errors.is_empty(), "messages: {errors:?}");
    let day = std::fs::read_to_string(path).unwrap();
    assert_ne!(day, text);
    assert!(std::fs::metadata(path).unwrap().permissions().readonly());
    client.shutdown();
    assert!(!std::path::Path::new(path).exists());
}

/// `v a` and `v A` (`org-agenda-archives-mode`): entries in archived trees,
/// then those and the files the agenda files archive to.
#[test]
fn includes_archives_when_asked() {
    let root = std::env::temp_dir().join(format!("org-lsp-agenda-archives-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("work.org"), "* TODO Write\n* Old :ARCHIVE:\n** TODO Leftover\n").unwrap();
    std::fs::write(root.join("work.org_archive"), "* TODO Archived long ago\n").unwrap();
    let root_uri = format!("file://{}", root.display());
    let mut client = Client::editor(clock(), Some(&root_uri));
    client.command("org.agenda.todos", VIEW, 0);
    // Without the tags column.
    let todos = |client: &mut Client| {
        let view = client.view_text(VIEW);
        view.lines().skip(1).map(|line| line.split("  :").next().unwrap().trim().to_string()).collect::<Vec<String>>()
    };
    assert_eq!(todos(&mut client), ["work:       TODO Write"]);
    let run = |client: &mut Client, command: &str| {
        let at = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        result.unwrap()["message"].clone()
    };
    assert_eq!(run(&mut client, "org.agenda.archives"), "Trees with :ARCHIVE: tag are included");
    assert_eq!(todos(&mut client), ["work:       TODO Write", "work:       TODO Leftover"]);
    assert_eq!(
        run(&mut client, "org.agenda.archives.files"),
        "Trees with :ARCHIVE: tag and all active archive files are included"
    );
    assert_eq!(
        todos(&mut client),
        ["work:       TODO Write", "work:       TODO Leftover", "work:       TODO Archived long ago"]
    );
    assert_eq!(run(&mut client, "org.agenda.archives.files"), "No archives are included");
    assert_eq!(todos(&mut client), ["work:       TODO Write"]);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `[` in an agenda view, and `v [`: the view once with inactive
/// timestamps (`org-agenda-include-inactive-timestamps`), which the next
/// rebuilding leaves out again. Elsewhere `v [` is not allowed.
#[test]
fn shows_inactive_timestamps_once() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/notes.org", "* Met Ann [2026-05-18 Mon]\n* Lunch\n<2026-05-18 Mon 12:00>\n");
    client.command("org.agenda.list", "file:///org/notes.org", 0);
    let shows = |client: &mut Client| client.view_text(VIEW).contains("[ Met Ann");
    assert!(!shows(&mut client));
    let run = |client: &mut Client, command: &str| {
        let at = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        result
    };
    for command in ["org.agenda.query.add", "org.agenda.inactive"] {
        let result = run(&mut client, command).unwrap();
        assert_eq!(result["message"], "Display now includes inactive timestamps as well");
        assert!(shows(&mut client), "{}", client.view_text(VIEW));
        run(&mut client, "org.agenda.redo").unwrap();
        assert!(!shows(&mut client));
    }
    client.command("org.agenda.todos", VIEW, 0);
    assert_eq!(
        run(&mut client, "org.agenda.inactive"),
        Err("Not allowed in 'todo'-type agenda buffer or component".to_string())
    );
    assert_eq!(
        run(&mut client, "org.agenda.query.add"),
        Err("Cannot manipulate query for todo-type agenda buffers".to_string())
    );
    client.shutdown();
}

/// Run `command` at `line` and `character` of `uri`, and return its result
/// with the files the server then asked the editor to save.
fn run_saving(client: &mut Client, command: &str, uri: &str, at: (u32, u32), extra: Value) -> (Value, Vec<Value>) {
    client.notifications.clear();
    client.received.clear();
    let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": at.0, "character": at.1 } });
    for (key, value) in extra.as_object().into_iter().flatten() {
        context[key] = value.clone();
    }
    let result = client
        .request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
        .unwrap_or_else(|error| panic!("{command} failed: {error}"));
    client.settle();
    let saved = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "org-lsp/save")
        .map(|notification| notification.params["uris"].clone())
        .collect();
    (result, saved)
}

/// `org-yank` with `org_yank_adjusted_subtrees`: a subtree yanked at the
/// start of a line takes the level there; anything else is the editor's
/// own paste (`notApplicable`), as it is with the option off.
#[test]
fn yanks_subtrees_at_the_level_around_them() {
    let mut options = clock();
    options["org_yank_adjusted_subtrees"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open("file:///org/yank.org", "* a\n** x\nwords\n");
    // The edit and the cursor come back in the result, as `org.paste.subtree`'s.
    let context = json!({
        "textDocument": { "uri": "file:///org/yank.org" },
        "position": { "line": 3, "character": 0 },
        "clipboard": "* b\n** c\n",
    });
    let yanked =
        client.request("workspace/executeCommand", json!({ "command": "org.yank", "arguments": [context] })).unwrap();
    let edits = yanked["edits"].as_array().unwrap();
    assert_eq!(apply("* a\n** x\nwords\n", edits), "* a\n** x\nwords\n** b\n*** c\n");
    assert_eq!(yanked["cursor"], json!({ "line": 5, "character": 0 }));
    assert_eq!(yanked["message"], "Clipboard pasted as level 2 subtree");
    let context = json!({
        "textDocument": { "uri": "file:///org/yank.org" },
        "position": { "line": 2, "character": 2 },
        "clipboard": "* b\n",
    });
    let error = client
        .request_raw("workspace/executeCommand", json!({ "command": "org.yank", "arguments": [context] }))
        .unwrap_err();
    assert_eq!(error.data, Some(json!({ "notApplicable": true })));
    client.shutdown();

    let mut options = clock();
    options["org_yank_folded_subtrees"] = json!(false);
    let mut client = Client::editor(options, None);
    client.open("file:///org/yank.org", "* a\n");
    let context = json!({
        "textDocument": { "uri": "file:///org/yank.org" },
        "position": { "line": 1, "character": 0 },
        "clipboard": "* b\n",
    });
    let error = client
        .request_raw("workspace/executeCommand", json!({ "command": "org.yank", "arguments": [context] }))
        .unwrap_err();
    assert_eq!(error.data, Some(json!({ "notApplicable": true })));
    client.shutdown();
}

/// `org-yank` with `org_yank_folded_subtrees` (on by default): subtrees
/// yanked at the start of a line go in as they are, the cursor after
/// them, and once the editor has the edit `org-lsp/folds` closes their
/// folds, the children's first. Where folding would hide the text after
/// them, Org says so and folds nothing.
#[test]
fn yanks_subtrees_folded() {
    let mut client = Client::editor(clock(), None);
    let text = "* a\n** x\n* y\n";
    client.open("file:///org/folded.org", text);
    let context = json!({
        "textDocument": { "uri": "file:///org/folded.org" },
        "position": { "line": 2, "character": 0 },
        "clipboard": "* b\nbody\n** c\nmore\n* d\n",
    });
    let yanked =
        client.request("workspace/executeCommand", json!({ "command": "org.yank", "arguments": [context] })).unwrap();
    let after = apply(text, yanked["edits"].as_array().unwrap());
    assert_eq!(after, "* a\n** x\n* b\nbody\n** c\nmore\n* d\n* y\n");
    assert_eq!(yanked["cursor"], json!({ "line": 7, "character": 0 }));
    assert!(yanked.get("message").is_none_or(Value::is_null), "{yanked}");
    client.settle();
    let folds = || client.notifications.iter().filter(|notification| notification.method == "org-lsp/folds").count();
    assert_eq!(folds(), 0, "no folds before the editor has the edit");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": "file:///org/folded.org", "version": 2 }, "contentChanges": [{ "text": after }] }),
    );
    client.settle();
    let sent = client.notifications.iter().find(|notification| notification.method == "org-lsp/folds").expect("folds");
    assert_eq!(sent.params["uri"], "file:///org/folded.org");
    let close: Vec<(u64, u64)> = sent.params["close"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fold| (fold["startLine"].as_u64().unwrap(), fold["endLine"].as_u64().unwrap()))
        .collect();
    // `* d` has nothing to fold.
    assert_eq!(close, vec![(4, 5), (2, 5)]);

    // Folding `* b` would hide `** x` after it.
    let context = json!({
        "textDocument": { "uri": "file:///org/folded.org" },
        "position": { "line": 1, "character": 0 },
        "clipboard": "* b\nbody\n",
    });
    let yanked =
        client.request("workspace/executeCommand", json!({ "command": "org.yank", "arguments": [context] })).unwrap();
    assert_eq!(yanked["message"], "Inserted text not folded because that would swallow text");
    client.shutdown();
}

/// `org-copy-subtree` of a subtree the editor has folded, then
/// `org-paste-subtree` of it: the pasted subtree is folded again
/// (`org-subtree-clip-folded`).
#[test]
fn pastes_a_folded_subtree_folded() {
    let mut client = Client::editor(clock(), None);
    let text = "* a\nbody\n* b\n";
    client.open("file:///org/clip.org", text);
    let copy = json!({
        "textDocument": { "uri": "file:///org/clip.org" },
        "position": { "line": 0, "character": 0 },
        "folded": [[0, 1]],
    });
    client.request("workspace/executeCommand", json!({ "command": "org.copy.subtree", "arguments": [copy] })).unwrap();
    let paste = json!({
        "textDocument": { "uri": "file:///org/clip.org" },
        "position": { "line": 3, "character": 0 },
        "clipboard": "* a\nbody\n",
    });
    let pasted = client
        .request("workspace/executeCommand", json!({ "command": "org.paste.subtree", "arguments": [paste] }))
        .unwrap();
    let after = apply(text, pasted["edits"].as_array().unwrap());
    assert_eq!(after, "* a\nbody\n* b\n* a\nbody\n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": "file:///org/clip.org", "version": 2 }, "contentChanges": [{ "text": after }] }),
    );
    client.settle();
    let sent = client.notifications.iter().find(|notification| notification.method == "org-lsp/folds").expect("folds");
    assert_eq!(sent.params["close"][0]["startLine"], 3);
    client.shutdown();
}

/// `org-kill-line` on a headline the editor has folded: it kills what the
/// fold hides, as `kill-line` does, with `org_ctrl_k_protect_subtree`
/// asking first or refusing.
#[test]
fn kills_a_folded_subtree_as_protected() {
    let text = "* a\nbody\n* b\n";
    let kill = |client: &mut Client, input: Option<&str>| {
        let mut context = json!({
            "textDocument": { "uri": "file:///org/kill.org" },
            "position": { "line": 0, "character": 0 },
            "folded": [[0, 1]],
        });
        if let Some(input) = input {
            context["input"] = json!(input);
        }
        client.request_raw("workspace/executeCommand", json!({ "command": "org.kill.line", "arguments": [context] }))
    };
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/kill.org", text);
    let killed = kill(&mut client, None).unwrap();
    assert_eq!(apply(text, killed["edits"].as_array().unwrap()), "\n* b\n");
    assert_eq!(killed["copy"], "* a\nbody");
    client.shutdown();

    let mut options = clock();
    options["org_ctrl_k_protect_subtree"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open("file:///org/kill.org", text);
    let asked = kill(&mut client, None).unwrap();
    assert_eq!(asked["input"]["prompt"], "Kill hidden subtree along with headline? ");
    let refused = kill(&mut client, Some("n")).unwrap_err();
    assert_eq!(refused.message, "‘C-k’ aborted as it would kill a hidden subtree");
    let killed = kill(&mut client, Some("y")).unwrap();
    assert_eq!(killed["copy"], "* a\nbody");
    client.shutdown();

    let mut options = clock();
    options["org_ctrl_k_protect_subtree"] = json!("error");
    let mut client = Client::editor(options, None);
    client.open("file:///org/kill.org", text);
    let refused = kill(&mut client, None).unwrap_err();
    assert_eq!(refused.message, "‘C-k’ aborted as it would kill a hidden subtree");
    client.shutdown();
}

/// `org-todo-yesterday`: the change records 23:59 of yesterday, and a
/// `.+` repeater counts from yesterday; `org.todo` afterwards records now.
#[test]
fn changes_todo_states_as_if_it_were_yesterday() {
    let mut options = clock();
    options["org_todo_keywords"] = json!(["TODO(t)", "|", "DONE(d)"]);
    options["org_log_done"] = json!("time");
    let mut client = Client::editor(options, None);
    let mut text = "* TODO Water\nSCHEDULED: <2026-05-16 Sat .+1d>\n".to_string();
    client.open("file:///org/yesterday.org", &text);
    client.edit("org.todo.yesterday", "file:///org/yesterday.org", (0, 0), json!({ "input": "d" }), &mut text);
    assert_eq!(
        text,
        "* TODO Water\nSCHEDULED: <2026-05-18 Mon .+1d>\n:PROPERTIES:\n:LAST_REPEAT: [2026-05-17 Sun 23:59]\n:END:\n\
         - State \"DONE\"       from \"TODO\"       [2026-05-17 Sun 23:59]"
    );
    let mut text = "* TODO Read\n".to_string();
    client.open("file:///org/today.org", &text);
    client.edit("org.todo", "file:///org/today.org", (0, 0), json!({ "input": "d" }), &mut text);
    assert_eq!(text, "* DONE Read\nCLOSED: [2026-05-18 Mon 10:30]\n");
    client.shutdown();
}

/// Commands say what they did, as Emacs says it in the echo area, and the
/// files they change from elsewhere are saved.
#[test]
fn says_what_it_did_and_saves_what_it_changed_elsewhere() {
    let mut options = clock();
    options["org_todo_keywords"] = json!(["TODO(t)", "|", "DONE(d)"]);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", VIEW, 0);
    let text = client.show_view();
    let report = text.lines().position(|line| line.contains("Write report")).unwrap() as u32;

    // From the agenda the entry is out of sight: Emacs says what it became,
    // and its file is saved.
    let (result, saved) = run_saving(&mut client, "org.todo", VIEW, (report, 0), json!({ "input": "d" }));
    assert_eq!(result, json!({ "message": "TODO state changed to DONE" }));
    assert_eq!(saved, [json!(["file:///org/work.org"])]);
    let (result, _) = run_saving(&mut client, "org.agenda.day", VIEW, (report, 0), json!({}));
    assert_eq!(result, json!({ "message": "Switched to day view" }));

    // In the file itself the edit is the user's to save.
    let (result, saved) = run_saving(&mut client, "org.priority.down", "file:///org/work.org", (1, 0), json!({}));
    assert_eq!(result, json!({ "message": "Priority of current item set to B" }));
    assert!(saved.is_empty());
    let (result, _) = run_saving(&mut client, "org.todo", "file:///org/work.org", (1, 0), json!({ "input": "t" }));
    assert_eq!(result, json!({ "message": "TODO state was already TODO" }));
    // A repeating entry marked done is open again, its date moved on: Org
    // says where to, not that the state was already TODO.
    client.open("file:///org/repeat.org", "* TODO Water\nSCHEDULED: <2026-05-18 Mon +1w>\n");
    let (result, _) = run_saving(&mut client, "org.todo", "file:///org/repeat.org", (0, 0), json!({ "input": "d" }));
    assert_eq!(result, json!({ "message": "Entry repeats: SCHEDULED: <2026-05-25 Mon +1w>" }));

    // `cid`: the timestamp at the cursor changes, inactive as it was; off a
    // timestamp there is nothing to change.
    let mut dates = "* a\n<2026-05-20 Wed> [2026-05-21 Thu]\n".to_string();
    client.open("file:///org/dates.org", &dates);
    let requests =
        client.edit("org.timestamp.change", "file:///org/dates.org", (1, 20), json!({ "input": "fri" }), &mut dates);
    assert_eq!(methods(&requests)[0], "workspace/applyEdit");
    assert_eq!(dates, "* a\n<2026-05-20 Wed> [2026-05-22 Fri]\n");
    let context =
        json!({ "textDocument": { "uri": "file:///org/dates.org" }, "position": { "line": 0, "character": 0 } });
    let refused = client
        .request("workspace/executeCommand", json!({ "command": "org.timestamp.change", "arguments": [context] }));
    assert_eq!(refused, Err("No timestamp at the cursor".to_string()));
    client.shutdown();

    // `autoSave` off: nothing is saved.
    let mut options = clock();
    options["auto_save"] = json!(false);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", VIEW, 0);
    client.show_view();
    let (_, saved) = run_saving(&mut client, "org.todo.next", VIEW, (report, 0), json!({}));
    assert!(saved.is_empty());
    client.shutdown();
}

/// `t` in the calendar picks the time with the keys that move by day and
/// week; the answer takes it in place of the typed one.
#[test]
fn picks_a_time_in_the_calendar() {
    const URI: &str = "file:///org/notes.org";
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let mut client = Client::with_date_prompt(clock());
    let notes = "* TODO Call them\nSCHEDULED: <2026-05-20 Wed 10:00>\n";
    client.open(URI, notes);
    let on_prompt = json!({ "textDocument": { "uri": PROMPT }, "position": { "line": 0, "character": 0 } });
    let run = |client: &mut Client, command: &str, context: Value| {
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        client.settle();
        result
    };
    run(
        &mut client,
        "org.schedule",
        json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } }),
    );
    for command in
        ["org.calendar.time", "org.calendar.week.earlier", "org.calendar.day.later", "org.calendar.week.later"]
    {
        run(&mut client, command, on_prompt.clone());
    }
    let text = client.view_text(PROMPT);
    assert!(text.contains("\nTime: 10:55\n"), "{text}");
    assert!(text.trim_end().ends_with("=> <2026-05-20 Wed 10:55>"), "{text}");
    // `t` again: the keys move the day, the time stays.
    run(&mut client, "org.calendar.time", on_prompt.clone());
    run(&mut client, "org.calendar.day.later", on_prompt.clone());
    let text = client.view_text(PROMPT);
    assert!(text.trim_end().ends_with("=> <2026-05-21 Thu 10:55>"), "{text}");
    let done = run(&mut client, "org.calendar.select", on_prompt);
    assert_eq!(done["message"], "Scheduled to <2026-05-21 Thu 10:55>");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the change");
    assert_eq!(apply(notes, &edits_of(edit).1), "* TODO Call them\nSCHEDULED: <2026-05-21 Thu 10:55>\n");
    client.shutdown();
}

/// Keys of the calendar pressed quickly one after another: the second one
/// comes with the cursor where it was before the first moved it, and goes
/// on from the day the first selected.
#[test]
fn calendar_keys_go_on_from_the_selected_day_until_the_cursor_follows() {
    const URI: &str = "file:///org/notes.org";
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let mut client = Client::with_date_prompt(clock());
    client.open(URI, "* TODO Call them\nSCHEDULED: <2026-05-20 Wed>\n");
    let run = |client: &mut Client, command: &str, context: Value| {
        client.received.clear();
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        client.settle();
    };
    run(
        &mut client,
        "org.schedule",
        json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } }),
    );
    let cursor = client.received[0].params["selection"]["start"].clone();
    let text = client.view_text(PROMPT);
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": PROMPT, "languageId": "org-date", "version": 1, "text": text } }),
    );
    client.settle();
    // The cursor stays on the 20th: the editor has not got round to moving
    // it when the next key comes.
    let stale = json!({ "textDocument": { "uri": PROMPT }, "position": cursor });
    client.hold_show = true;
    run(&mut client, "org.calendar.week.later", stale.clone());
    let text = client.view_text(PROMPT);
    assert!(text.trim_end().ends_with("=> <2026-05-27 Wed>"), "{text}");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": PROMPT, "version": 2 }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    run(&mut client, "org.calendar.day.later", stale.clone());
    let text = client.view_text(PROMPT);
    assert!(text.trim_end().ends_with("=> <2026-05-28 Thu>"), "from the selected day: {text}");
    client.shutdown();
}

/// The note a TODO state wants is written in a buffer of its own, as
/// Emacs's `*Org Note*`: finished, it is logged with the change;
/// cancelled, the state changes and nothing is logged.
#[test]
fn writes_a_state_note_in_a_buffer_of_its_own() {
    let mut options = clock();
    options["org_todo_keywords"] = json!(["TODO(t)", "WAIT(w@)", "|", "DONE(d)"]);
    let mut client = Client::with_date_prompt(options);
    let note_for = |client: &mut Client, file: &str| {
        client.open(file, "* TODO Call\n");
        client.received.clear();
        let context =
            json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 }, "input": "w" });
        let result = client
            .request("workspace/executeCommand", json!({ "command": "org.todo", "arguments": [context] }))
            .unwrap();
        assert_eq!(result, Value::Null);
        client.settle();
        assert!(client.received.iter().all(|request| request.method != "workspace/applyEdit"), "nothing changes yet");
        let show =
            client.received.iter().find(|request| request.method == "window/showDocument").expect("the note buffer");
        assert_eq!(show.params["selection"]["start"], json!({ "line": 2, "character": 0 }));
        let buffer = show.params["uri"].as_str().unwrap().to_string();
        assert!(buffer.ends_with("/CAPTURE-Note.org"), "{buffer}");
        let text = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
        assert_eq!(text, "# Insert note for state change from \"TODO\" to \"WAIT\".\n\n\n");
        buffer
    };
    let finish = |client: &mut Client, command: &str, buffer: &str| {
        client.received.clear();
        let context = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
        let result =
            client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        assert_eq!(result["close"], buffer);
        client.settle();
        let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the change");
        apply("* TODO Call\n", &edits_of(edit).1)
    };

    let buffer = note_for(&mut client, "file:///org/a.org");
    client.open(&buffer, "# Insert note for state change from \"TODO\" to \"WAIT\".\n\nWaiting for Bob\n\n");
    assert_eq!(
        finish(&mut client, "org.capture.finish", &buffer),
        "* WAIT Call\n- State \"WAIT\"       from \"TODO\"       [2026-05-18 Mon 10:30] \\\\\n  Waiting for Bob"
    );

    let buffer = note_for(&mut client, "file:///org/b.org");
    assert_eq!(finish(&mut client, "org.capture.abort", &buffer), "* WAIT Call\n");
    client.shutdown();
}

/// `org_log_note_clock_out`: clocking out asks for a note in its buffer,
/// which names the task, and the note goes right after the clock line.
#[test]
fn asks_for_a_note_on_clocking_out() {
    let mut options = clock();
    options["org_log_note_clock_out"] = json!(true);
    let mut client = Client::with_date_prompt(options);
    let file = "file:///org/a.org";
    let text = "* TODO Call  :work:\n";
    client.open(file, text);
    let context = json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 } });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.clock.in", "arguments": [context] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the clock");
    let clocked = apply(text, &edits_of(edit).1);
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": file, "version": 2 }, "contentChanges": [{ "text": clocked }] }),
    );
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.clock.out", "arguments": [context] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the clock out");
    let out = apply(&clocked, &edits_of(edit).1);
    let line = "CLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:30] =>  0:00";
    assert_eq!(out, format!("* TODO Call  :work:\n:LOGBOOK:\n{line}\n:END:\n"));
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the note buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    assert_eq!(show.params["selection"]["start"]["line"], 4);
    let note = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    assert_eq!(note, "# Insert note for stopped clock.\n\n# Task: TODO Call\n\n\n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": file, "version": 3 }, "contentChanges": [{ "text": out }] }),
    );
    client.open(&buffer, "# Insert note for stopped clock.\n\n# Task: TODO Call\n\nCalled, no answer\n");
    client.received.clear();
    let context = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
    client
        .request("workspace/executeCommand", json!({ "command": "org.capture.finish", "arguments": [context] }))
        .unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the note");
    assert_eq!(
        apply(&out, &edits_of(edit).1),
        format!("* TODO Call  :work:\n:LOGBOOK:\n{line}\n- Called, no answer\n:END:\n")
    );
    client.shutdown();
}

/// `org_log_reschedule` `note`: the date changes, then the note is asked
/// for in its buffer and logged with the old date; removing the date logs
/// the time with `time`.
#[test]
fn logs_a_rescheduled_date_with_a_note() {
    let mut options = clock();
    options["org_log_reschedule"] = json!("note");
    options["org_log_redeadline"] = json!("time");
    let mut client = Client::with_date_prompt(options);
    let file = "file:///org/a.org";
    let text = "* TODO Call\nSCHEDULED: <2026-05-20 Wed> DEADLINE: <2026-05-25 Mon>\n";
    client.open(file, text);
    client.received.clear();
    let context = json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 }, "input": "fri" });
    client.request("workspace/executeCommand", json!({ "command": "org.schedule", "arguments": [context] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the date");
    let rescheduled = apply(text, &edits_of(edit).1);
    assert_eq!(rescheduled, "* TODO Call\nSCHEDULED: <2026-05-22 Fri> DEADLINE: <2026-05-25 Mon>\n");
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the note buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    let note = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    assert_eq!(note, "# Insert note for rescheduling.\n\n\n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": file, "version": 2 }, "contentChanges": [{ "text": rescheduled }] }),
    );
    client.open(&buffer, "# Insert note for rescheduling.\n\nBob is away\n");
    client.received.clear();
    let context = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
    let result = client
        .request("workspace/executeCommand", json!({ "command": "org.capture.finish", "arguments": [context] }))
        .unwrap();
    assert_eq!(result["close"], buffer);
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the note");
    let noted = apply(&rescheduled, &edits_of(edit).1);
    assert_eq!(
        noted,
        "* TODO Call\nSCHEDULED: <2026-05-22 Fri> DEADLINE: <2026-05-25 Mon>\n- Rescheduled from \"[2026-05-20 Wed]\" on [2026-05-18 Mon 10:30] \\\\\n  Bob is away"
    );
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": file, "version": 3 }, "contentChanges": [{ "text": noted }] }),
    );
    // Removing the deadline logs the time.
    client.received.clear();
    let context = json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 } });
    client
        .request("workspace/executeCommand", json!({ "command": "org.deadline.remove", "arguments": [context] }))
        .unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the removal");
    assert_eq!(
        apply(&noted, &edits_of(edit).1),
        "* TODO Call\nSCHEDULED: <2026-05-22 Fri>\n- Removed deadline, was \"[2026-05-25 Mon]\" on [2026-05-18 Mon 10:30]\n- Rescheduled from \"[2026-05-20 Wed]\" on [2026-05-18 Mon 10:30] \\\\\n  Bob is away"
    );
    client.shutdown();
}

/// `org_log_refile` `note`: the entry is refiled, then a note is asked for
/// in its buffer and logged in the entry where it went.
#[test]
fn logs_a_refile_with_a_note() {
    let mut options = clock();
    options["org_refile_targets"] = json!([{ "files": "current", "level": 1 }]);
    options["org_log_refile"] = json!("note");
    let mut client = Client::with_date_prompt(options);
    let file = "file:///org/a.org";
    let text = "* Task\n* Projects\n";
    client.open(file, text);
    client.received.clear();
    let context =
        json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 }, "input": "Projects" });
    client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [context] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the refile");
    let refiled = apply(text, &edits_of(edit).1);
    assert_eq!(refiled, "* Projects\n** Task\n");
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the note buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    let note = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    assert_eq!(note, "# Insert note for refiling.\n\n\n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": file, "version": 2 }, "contentChanges": [{ "text": refiled }] }),
    );
    client.open(&buffer, "# Insert note for refiling.\n\nWhere it belongs\n");
    client.received.clear();
    let context = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
    client
        .request("workspace/executeCommand", json!({ "command": "org.capture.finish", "arguments": [context] }))
        .unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the note");
    assert_eq!(
        apply(&refiled, &edits_of(edit).1),
        "* Projects\n** Task\n- Refiled on [2026-05-18 Mon 10:30] \\\\\n  Where it belongs"
    );
    client.shutdown();
}

/// `org-agenda-dim-blocked-tasks`: with `org_enforce_todo_dependencies`,
/// a task whose child is not done is one dimmed token in the TODO list.
#[test]
fn dims_blocked_tasks_in_the_agenda() {
    let mut options = clock();
    options["org_enforce_todo_dependencies"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open("file:///org/deps.org", "* TODO Parent\n** TODO Child\n* TODO Free\n");
    client.command("org.agenda.todos", VIEW, 0);
    let text = client.view_text(VIEW);
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": VIEW } })).unwrap();
    let data: Vec<u64> = tokens["data"].as_array().unwrap().iter().map(|n| n.as_u64().unwrap()).collect();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let type_name = |index: u64| legend["tokenTypes"][index as usize].as_str().unwrap().to_string();
    // The tokens by line: (line, start, length, type).
    let mut line = 0;
    let mut start = 0;
    let mut found: Vec<(u64, u64, u64, String)> = Vec::new();
    for token in data.chunks(5) {
        if token[0] > 0 {
            start = 0;
        }
        line += token[0];
        start += token[1];
        found.push((line, start, token[2], type_name(token[3])));
    }
    let row = |title: &str| text.lines().position(|line| line.contains(title)).unwrap() as u64;
    let on = |line: u64| found.iter().filter(|token| token.0 == line).collect::<Vec<_>>();
    let parent = row("Parent");
    let shown = text.lines().nth(parent as usize).unwrap();
    let blanks = (shown.len() - shown.trim_start().len()) as u64;
    assert_eq!(on(parent), [&(parent, blanks, shown.trim().len() as u64, "agendaDimmed".to_string())], "{text}");
    assert!(on(row("Child")).iter().all(|token| token.3 != "agendaDimmed"));
    assert!(on(row("Free")).iter().all(|token| token.3 != "agendaDimmed"));
    client.shutdown();

    // `invisible`: blocked tasks are left out, but for those blocked by
    // checkboxes, which stay dimmed; the lines after them still lead to
    // their entries.
    let mut options = clock();
    options["org_enforce_todo_dependencies"] = json!(true);
    options["org_enforce_todo_checkbox_dependencies"] = json!(true);
    options["org_agenda_dim_blocked_tasks"] = json!("invisible");
    let mut client = Client::editor(options, None);
    let file = "file:///org/deps.org";
    client.open(file, "* TODO Parent\n** TODO Child\n* TODO Boxes\n- [ ] one\n* TODO Free\n");
    client.command("org.agenda.todos", VIEW, 0);
    let text = client.view_text(VIEW);
    assert!(!text.contains("Parent"), "{text}");
    let row = |title: &str| text.lines().position(|line| line.contains(title)).unwrap();
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": VIEW } })).unwrap();
    let data: Vec<u64> = tokens["data"].as_array().unwrap().iter().map(|n| n.as_u64().unwrap()).collect();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let mut line = 0;
    let mut dimmed = Vec::new();
    for token in data.chunks(5) {
        line += token[0];
        if legend["tokenTypes"][token[3] as usize] == "agendaDimmed" {
            dimmed.push(line as usize);
        }
    }
    assert_eq!(dimmed, [row("Boxes")], "{text}");
    let free = row("Free") as u32;
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": free, "character": 0 } });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.todo.next", "arguments": [context] })).unwrap();
    client.settle();
    let request = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (uri, edits) = edits_of(request);
    assert_eq!(uri, file);
    assert_eq!(edits[0]["range"]["start"]["line"], 4, "{edits:?}");
    client.shutdown();
}

/// `org-agenda-change-all-lines` as Emacs (Org 9.8.10) leaves the line: an
/// entry of the TODO list marked done keeps its new keyword when its
/// parent's cookie, counted again, moves the parent's tags; a habit marked
/// done is formatted again as a scheduled line, its leader shown and its
/// graph gone.
#[test]
fn changed_lines_show_the_new_state() {
    let mut options = clock();
    options["org_modules"] = json!(["org-habit"]);
    let mut client = Client::editor(options, None);
    let uri = "file:///org/a.org";
    let mut text = "* TODO Project [0/2] :work:\n** TODO Build it\n** TODO Ship it\n".to_string();
    client.open(uri, &text);
    client.command("org.agenda.todos", uri, 0);
    let view = client.show_view();
    let ship = view.lines().position(|line| line.contains("Ship it")).unwrap() as u32;
    client.edit("org.todo.next", VIEW, (ship, 0), json!({}), &mut text);
    assert!(text.starts_with(&format!("* TODO Project [1/2]{}:work:\n", " ".repeat(51))), "{text}");
    let view = client.refetch_view();
    let line = view.lines().find(|line| line.contains("Ship it")).unwrap();
    assert!(line.starts_with("  a:          DONE Ship it "), "{view}");

    let habits = "file:///org/gtd.org";
    let mut text =
        "* TODO Water the plants\nSCHEDULED: <2026-05-17 Sun .+2d>\n:PROPERTIES:\n:STYLE: habit\n:END:\n".to_string();
    client.open(habits, &text);
    client.command("org.agenda.list", habits, 0);
    let view = client.refetch_view();
    let water = view.lines().position(|line| line.contains("Water the plants")).unwrap() as u32;
    client.edit("org.todo.next", VIEW, (water, 0), json!({}), &mut text);
    assert!(text.contains("SCHEDULED: <2026-05-20 Wed .+2d>"), "{text}");
    let view = client.refetch_view();
    assert_eq!(view.lines().nth(water as usize).unwrap(), "  gtd:        Sched. 1x:  DONE Water the plants", "{view}");
    client.shutdown();
}

/// `org-habit`: a habit's line carries its consistency graph, each day a
/// token of its face; `K` hides habits and shows them again.
#[test]
fn shows_habits_with_their_graph() {
    let mut options = clock();
    options["org_modules"] = json!(["org-habit"]);
    let mut client = Client::editor(options, None);
    client.open(
        "file:///org/habits.org",
        "* TODO Shave\nSCHEDULED: <2026-05-17 Sun .+2d/4d>\n:PROPERTIES:\n:STYLE: habit\n:END:\n\
         - State \"DONE\"       from \"TODO\"       [2026-05-15 Fri 08:00]\n",
    );
    client.command("org.agenda.list", "file:///org/habits.org", 0);
    let text = client.view_text(VIEW);
    let row = text.lines().position(|line| line.contains("Shave")).expect("the habit") as u64;
    let line = text.lines().nth(row as usize).unwrap();
    assert_eq!(&line[40..69], "                  *  !       ", "{text}");
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": VIEW } })).unwrap();
    let data: Vec<u64> = tokens["data"].as_array().unwrap().iter().map(|n| n.as_u64().unwrap()).collect();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let modifiers: Vec<&str> =
        legend["tokenModifiers"].as_array().unwrap().iter().map(|name| name.as_str().unwrap()).collect();
    let (mut line, mut start) = (0, 0);
    let mut days = Vec::new();
    for token in data.chunks(5) {
        if token[0] > 0 {
            start = 0;
        }
        line += token[0];
        start += token[1];
        if line == row && legend["tokenTypes"][token[3] as usize] == "agendaHabit" {
            let named: Vec<&str> =
                (0..modifiers.len()).filter(|bit| token[4] & (1 << bit) != 0).map(|bit| modifiers[bit]).collect();
            days.push((start, named.join(".")));
        }
    }
    assert_eq!(days.len(), 28, "{days:?}");
    assert_eq!(days[0], (40, "future".to_string()));
    // Done on the 15th, before it was scheduled; due by the 19th: ready
    // today.
    assert_eq!(days[18], (58, String::new()));
    assert_eq!(days[21], (61, "ready".to_string()));
    assert_eq!(days[27], (67, "overdue.future".to_string()));
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
    let done = client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.habits", "arguments": [context] }))
        .unwrap();
    assert_eq!(done["message"], "Habits turned off", "{done}");
    assert!(!client.view_text(VIEW).contains("Shave"));
    client.shutdown();
}

/// org-super-agenda: with its mode on, each day's lines are in groups,
/// the headers in the agenda's structure face; with groups alone, not.
#[test]
fn groups_the_agenda_with_super_agenda() {
    let mut options = clock();
    options["org_super_agenda_groups"] = json!([{ "name": "Important", "priority": "A" }]);
    let mut client = Client::editor(options.clone(), None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", "file:///org/work.org", 0);
    assert!(!client.view_text(VIEW).contains(" Important"));
    client.shutdown();

    options["org_super_agenda_mode"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", "file:///org/work.org", 0);
    let text = client.view_text(VIEW);
    let lines: Vec<&str> = text.lines().collect();
    let row = lines.iter().position(|line| *line == " Important").expect("the group") as u64;
    assert!(lines[row as usize + 1].contains("Write report"), "{text}");
    assert_eq!(lines[row as usize - 1], "", "{text}");
    assert!(lines.contains(&" Other items"), "{text}");
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": VIEW } })).unwrap();
    let data: Vec<u64> = tokens["data"].as_array().unwrap().iter().map(|n| n.as_u64().unwrap()).collect();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    let mut line = 0;
    let header: Vec<&Value> = data
        .chunks(5)
        .filter_map(|token| {
            line += token[0];
            (line == row).then(|| &legend["tokenTypes"][token[3] as usize])
        })
        .collect();
    assert_eq!(header, [&json!("agendaStructure")], "{data:?}");
    client.shutdown();
}

/// `org-agenda-write`: to an `.org` file the agenda's entries, each
/// without its children and at the top level, as Emacs writes them; to
/// any other the agenda's text. An existing file is overwritten once the
/// user says yes.
#[test]
fn writes_the_agenda_to_a_file() {
    let root = workspace("agenda-write");
    let notes = root.join("x.org");
    std::fs::write(&notes, "* TODO A\nbody a\n** Sub a\n* TODO B :t:\n* Proj\n*** TODO C deep\ntext c\n").unwrap();
    let mut options = clock();
    options["org_agenda_files"] = json!([notes.display().to_string()]);
    let mut client = Client::editor(options, None);
    client.command("org.agenda.todos", VIEW, 0);
    let shown = client.view_text(VIEW);
    let write = |client: &mut Client, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().unwrap() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": "org.agenda.write", "arguments": [context] }))
    };
    let asked = write(&mut client, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Write agenda to file");
    let org = root.join("out.org");
    // Emacs's message, in the result.
    let written = write(&mut client, json!({ "input": org.display().to_string() })).unwrap();
    assert_eq!(written["message"], format!("Org file written to {}", org.display()));
    assert_eq!(std::fs::read_to_string(&org).unwrap(), "* TODO A\nbody a\n* TODO B :t:\n* TODO C deep\ntext c\n");
    // Again: asked first.
    let asked = write(&mut client, json!({ "input": org.display().to_string() })).unwrap();
    assert!(asked["input"]["prompt"].as_str().unwrap().starts_with("Overwrite existing file"), "{asked}");
    let refused = write(&mut client, json!({ "input": "n", "answers": asked["input"]["context"]["answers"] }));
    assert!(refused.unwrap_err().starts_with("Cannot write agenda to file"));
    let text = root.join("out.txt");
    let written = write(&mut client, json!({ "input": text.display().to_string() })).unwrap();
    assert_eq!(written["message"], format!("Plain text written to {}", text.display()));
    assert_eq!(std::fs::read_to_string(&text).unwrap(), shown);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `org-agenda-add-entry-text-maxlines`: an agenda written as plain text
/// has the text of each entry under its line, as Emacs wrote it with 3
/// lines (`org-agenda-add-entry-text`): no drawers or planning lines,
/// the indentation they share taken away, tabs as spaces, links as they
/// are whatever `org-agenda-add-entry-text-descriptive-links` says. The
/// view itself shows none of it.
#[test]
fn writes_entry_text_under_the_agenda_lines() {
    let root = workspace("agenda-write-entry-text");
    let notes = root.join("x.org");
    std::fs::write(
        &notes,
        "* TODO A\nSCHEDULED: <2026-10-18 Sun>\n:PROPERTIES:\n:ID: a\n:END:\n  body a with \
         [[https://orgmode.org][Org]] and [[file:y.org]]\n    indented\n  third line\n  fourth line\n** Sub a\n\
         * TODO B :t:\n* TODO C\n\ttabbed [[x][desc]]\n",
    )
    .unwrap();
    for descriptive in [true, false] {
        let mut options = clock();
        options["org_agenda_files"] = json!([notes.display().to_string()]);
        options["org_agenda_add_entry_text_maxlines"] = json!(3);
        options["org_agenda_add_entry_text_descriptive_links"] = json!(descriptive);
        let mut client = Client::editor(options, None);
        client.command("org.agenda.todos", VIEW, 0);
        let shown = client.view_text(VIEW);
        assert!(!shown.contains("    > "), "{shown}");
        let out = root.join("out.txt");
        let _ = std::fs::remove_file(&out);
        let context = json!({
            "textDocument": { "uri": VIEW },
            "position": { "line": 0, "character": 0 },
            "input": out.display().to_string(),
        });
        let written = client
            .request("workspace/executeCommand", json!({ "command": "org.agenda.write", "arguments": [context] }));
        assert_eq!(written.unwrap()["message"], format!("Plain text written to {}", out.display()));
        // The lines Emacs added under those of `A` and `C`.
        let mut expected = String::new();
        for line in shown.lines() {
            expected.push_str(line);
            expected.push('\n');
            if line.ends_with("TODO A") {
                expected.push_str(
                    "    > body a with [[https://orgmode.org][Org]] and [[file:y.org]]\n    >   indented\n    > \
                     third line\n",
                );
            } else if line.ends_with("TODO C") {
                expected.push_str("    > tabbed [[x][desc]]\n");
            }
        }
        assert_eq!(std::fs::read_to_string(&out).unwrap(), expected);
        client.shutdown();
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// `org-link--open-shell`: following a `shell:` link asks first, runs the
/// command in the link's directory on yes and says what it wrote, and
/// says `Abort` on no; one that `org-link-shell-skip-confirm-regexp`
/// matches runs without asking.
#[cfg(unix)]
#[test]
fn runs_shell_links() {
    let directory = workspace("shell-links");
    let file = directory.join("index.org");
    let text = "[[shell:echo hi; pwd]] [[shell:true]] [[shell:exit 3]]\n";
    std::fs::write(&file, text).unwrap();
    let mut options = clock();
    options["org_link_shell_skip_confirm_regexp"] = json!("^\\(TRUE\\|exit\\)");
    let mut client = Client::editor(options.clone(), None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let open = |client: &mut Client, character: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": character } });
        for (key, value) in extra.as_object().unwrap() {
            context[key] = value.clone();
        }
        client.notifications.clear();
        client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }))
    };
    // What the command said once it ended.
    let said_as = |client: &mut Client, method: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            client.settle();
            let message = client
                .notifications
                .iter()
                .find(|notification| notification.method == method)
                .map(|notification| notification.params["message"].as_str().unwrap().to_string());
            if let Some(message) = message {
                return message;
            }
            assert!(std::time::Instant::now() < deadline, "the command said nothing");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    let said = |client: &mut Client| said_as(client, "window/showMessage");
    let asked = open(&mut client, 3, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Execute echo hi; pwd in shell? ");
    let step = asked["input"]["context"].clone();
    assert_eq!(step["confirm"], "echo hi; pwd");
    // The answer comes back with the question's context, as editors send it.
    let answer = |input: &str| {
        let mut context = step.clone();
        context["input"] = json!(input);
        context
    };
    assert_eq!(open(&mut client, 3, answer("n")), Err("Abort".to_string()));
    // The link changed between the question and the answer: the yes was
    // to the other command, which is not run either.
    let changed = text.replace("echo hi", "echo bye");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 2 }, "contentChanges": [{ "text": changed }] }),
    );
    assert_eq!(open(&mut client, 3, answer("n")), Err("Abort".to_string()));
    assert_eq!(open(&mut client, 3, answer("y")), Err("The link changed after the question: not executed".to_string()));
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 3 }, "contentChanges": [{ "text": text }] }),
    );
    let ran = open(&mut client, 3, answer("y")).unwrap();
    assert_eq!(ran["message"], "Executing echo hi; pwd");
    let canonical = std::fs::canonicalize(&directory).unwrap();
    assert_eq!(said(&mut client), format!("hi\n{}", canonical.display()));
    let ran = open(&mut client, 25, json!({})).unwrap();
    assert_eq!(ran["message"], "Executing true");
    assert_eq!(said(&mut client), "(Shell command succeeded with no output)");
    open(&mut client, 41, json!({})).unwrap();
    assert_eq!(said(&mut client), "(Shell command failed with code 3 and no output)");
    client.shutdown();
    // For a client that shows the server's messages itself, as the others.
    options["message_notifications"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open(&uri, text);
    open(&mut client, 25, json!({})).unwrap();
    assert_eq!(said_as(&mut client, "org-lsp/message"), "(Shell command succeeded with no output)");
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// `org-link--open-elisp`: following an `elisp:` link asks first, then
/// Emacs evaluates it and its value is said as Emacs says it; `Abort` on
/// no, and Emacs's error for a form that fails. A link that opens one of
/// Emacs's own programs is refused.
#[test]
fn evaluates_elisp_links() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("evaluates_elisp_links: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let uri = "file:///org/links.org";
    client.open(uri, "[[elisp:(+ 1 2)]] [[elisp:(concat \"a\" \"b\")]] [[elisp:(error \"Boom\")]] [[help:car]]\n");
    let asked = open_at(&mut client, uri, 3, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Execute (+ 1 2) as Elisp? ");
    // The answer comes back with the question's context, as editors send it.
    let answer = |asked: &Value, input: &str| {
        let mut context = asked["input"]["context"].clone();
        context["input"] = json!(input);
        context
    };
    assert_eq!(open_at(&mut client, uri, 3, answer(&asked, "n")), Err("Abort".to_string()));
    assert_eq!(open_at(&mut client, uri, 3, answer(&asked, "y")).unwrap()["message"], "(+ 1 2) => 3");
    // A yes to one form does not evaluate another.
    assert_eq!(
        open_at(&mut client, uri, 20, answer(&asked, "y")),
        Err("The link changed after the question: not executed".to_string())
    );
    let asked = open_at(&mut client, uri, 20, json!({})).unwrap();
    assert_eq!(open_at(&mut client, uri, 20, answer(&asked, "y")).unwrap()["message"], "(concat \"a\" \"b\") => ab");
    let asked = open_at(&mut client, uri, 50, json!({})).unwrap();
    assert_eq!(open_at(&mut client, uri, 50, answer(&asked, "y")), Err("Boom".to_string()));
    assert_eq!(open_at(&mut client, uri, 75, json!({})), Err("Links of type \"help\" are not supported".to_string()));
    client.shutdown();
}

/// Runs `org.open` at `character` of the first line of `uri`, with more
/// of the context in `extra`.
fn open_at(client: &mut Client, uri: &str, character: u32, extra: Value) -> Result<Value, String> {
    let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": character } });
    for (key, value) in extra.as_object().unwrap() {
        context[key] = value.clone();
    }
    client.received.clear();
    let result = client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
    client.settle();
    result
}

/// The `window/showDocument` request the server sent last.
fn shown_document(client: &Client) -> Value {
    client
        .received
        .iter()
        .rev()
        .find(|request| request.method == "window/showDocument")
        .expect("a document shown")
        .params
        .clone()
}

/// `org-man-open` with `ol-man` in `org-modules`: the page
/// `org_man_command` writes, without its overstrikes, in a file of the
/// server's, shown at the line before the search's first match;
/// `Can’t find …` when there is none; a link that would give `man` an
/// option is refused. Without `ol-man`, `man:` is no link type.
#[cfg(unix)]
#[test]
fn follows_man_links() {
    use std::os::unix::fs::PermissionsExt;
    let directory = workspace("man-links");
    let program = directory.join("fake-man");
    std::fs::write(
        &program,
        "#!/bin/sh\n[ \"$1\" = nosuch ] && exit 16\necho \"MANWIDTH=$MANWIDTH ARGS=$*\"\nprintf 'N\\bNAME\\n  ls - list\\n\\n  -l  long\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = directory.join("index.org");
    let text = "[[man:ls::-L]] [[man:printf(3)]] [[man:nosuch]] [[man:-l /etc/hostname]]\n";
    std::fs::write(&file, text).unwrap();
    let uri = format!("file://{}", file.display());
    let mut options = clock();
    options["org_modules"] = json!(["ol-man"]);
    options["org_man_command"] = json!(program.display().to_string());
    let mut client = Client::editor(options, None);
    client.open(&uri, text);
    open_at(&mut client, &uri, 3, json!({})).unwrap();
    let shown = shown_document(&client);
    assert_eq!(shown["selection"]["start"]["line"], 3);
    let page = shown["uri"].as_str().unwrap().strip_prefix("file://").unwrap().to_string();
    assert!(page.ends_with("Man_ls.txt"), "{page}");
    assert_eq!(std::fs::read_to_string(&page).unwrap(), "MANWIDTH=80 ARGS=ls\nNAME\n  ls - list\n\n  -l  long\n");
    // A reference with its section is the section, then the name.
    open_at(&mut client, &uri, 18, json!({})).unwrap();
    let page = shown_document(&client)["uri"].as_str().unwrap().strip_prefix("file://").unwrap().to_string();
    assert!(std::fs::read_to_string(&page).unwrap().starts_with("MANWIDTH=80 ARGS=3 printf\n"));
    assert_eq!(open_at(&mut client, &uri, 36, json!({})), Err("Can’t find the nosuch manpage".to_string()));
    // An option is not given to `man`, as Emacs would give it.
    assert_eq!(open_at(&mut client, &uri, 52, json!({})), Err("A man: link names pages, not options: -l".to_string()));
    client.shutdown();
    // Without `ol-man`: a headline to make.
    let mut client = Client::editor(clock(), None);
    client.open(&uri, text);
    let asked = open_at(&mut client, &uri, 3, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "No match - create this as a new heading? ");
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// `org-info-open`: Emacs's manuals and those of
/// `org_info_other_documents` open on the web at the node's anchor.
#[test]
fn follows_info_links_to_the_web() {
    let mut options = clock();
    options["org_info_other_documents"] = json!({ "bash": "https://www.gnu.org/software/bash/manual/bash.html" });
    let mut client = Client::editor(options, None);
    let uri = "file:///org/a.org";
    let text = "[[info:elisp#Non-ASCII in Strings]] info:bash#Shell\n";
    client.open(uri, text);
    open_at(&mut client, uri, 3, json!({})).unwrap();
    let shown = shown_document(&client);
    assert_eq!(shown["external"], true);
    assert_eq!(shown["uri"], "https://www.gnu.org/software/emacs/manual/html_mono/elisp.html#Non_002dASCII-in-Strings");
    open_at(&mut client, uri, 40, json!({})).unwrap();
    assert_eq!(shown_document(&client)["uri"], "https://www.gnu.org/software/bash/manual/bash.html#Shell");
    client.shutdown();
}

/// An `info:` link names an installed manual: a file, `*manpages*` (whose
/// nodes `info` gives `man`) and what would be an option are refused, as
/// `man:` links are, and `info` is not run.
#[test]
fn refuses_info_links_to_files_and_man_pages() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/a.org";
    let text = "[[info:/etc/hostname]] [[info:../x.info#Top]] [[info:*manpages*#ls]] [[info:org#-x]]\n";
    client.open(uri, text);
    let not_files = |file: &str| Err(format!("An info: link names manuals, not files: {file}"));
    assert_eq!(open_at(&mut client, uri, 3, json!({})), not_files("/etc/hostname"));
    assert_eq!(open_at(&mut client, uri, 26, json!({})), not_files("../x.info"));
    assert_eq!(
        open_at(&mut client, uri, 50, json!({})),
        Err("An info: link names manuals, not man pages: *manpages*".to_string())
    );
    assert_eq!(
        open_at(&mut client, uri, 75, json!({})),
        Err("An info: link names manuals and nodes, not options: -x".to_string())
    );
    client.shutdown();
}

/// `org-ctags` in `org-modules`: a link goes to the tag of the `TAGS` file
/// of its directory; else, asked, the tags table is made again by
/// `org_ctags_path_to_ctags` and looked in again, or a topic appended.
#[cfg(unix)]
#[test]
fn follows_links_to_ctags_tags() {
    use std::os::unix::fs::PermissionsExt;
    let directory = workspace("ctags-links");
    let canonical = std::fs::canonicalize(&directory).unwrap();
    let tags = |names: &[(&str, usize)]| {
        let body: String = names.iter().map(|(name, line)| format!("<<{name}>>\x7f{name}\x01{line},0\n")).collect();
        format!("\x0c\nb.org,{}\n{body}", body.len())
    };
    std::fs::write(directory.join("TAGS"), tags(&[("foo", 3)])).unwrap();
    std::fs::write(directory.join("b.org"), "x\n\n<<foo>>\n<<later>>\n").unwrap();
    // A `ctags` that writes the TAGS file named after `-f`, with `later`.
    let program = directory.join("fake-ctags");
    let made = tags(&[("foo", 3), ("later", 4)])
        .replace('\x0c', "\\f")
        .replace('\x7f', "\\177")
        .replace('\x01', "\\001")
        .replace('\n', "\\n");
    std::fs::write(
        &program,
        format!("#!/bin/sh\nprintf %s \"$*\" > \"$(dirname \"$0\")/ctags.args\"\nwhile [ \"$1\" != -f ]; do shift; done\nprintf '{made}' > \"$2\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = canonical.join("index.org");
    let text = "[[foo]] [[later]] [[topic]]\n* Head\n";
    std::fs::write(&file, text).unwrap();
    let uri = format!("file://{}", file.display());
    let mut options = clock();
    options["org_modules"] = json!(["org-ctags"]);
    options["org_ctags_path_to_ctags"] = json!(program.display().to_string());
    let mut client = Client::editor(options, None);
    client.open(&uri, text);
    let b = format!("file://{}", canonical.join("b.org").display());
    open_at(&mut client, &uri, 3, json!({})).unwrap();
    let shown = shown_document(&client);
    assert_eq!((shown["uri"].as_str().unwrap(), shown["selection"]["start"]["line"].as_u64()), (b.as_str(), Some(2)));
    // Not in the table: made again, then found.
    let asked = open_at(&mut client, &uri, 11, json!({})).unwrap();
    assert_eq!(
        asked["input"]["prompt"],
        format!("Tag ‘later’ not found.  Rebuild table ‘{}//TAGS’ and look again?", canonical.display())
    );
    let step = asked["input"]["context"].clone();
    open_at(&mut client, &uri, 11, json!({ "input": "y", "step": step["step"], "answers": step["answers"] })).unwrap();
    let shown = shown_document(&client);
    assert_eq!((shown["uri"].as_str().unwrap(), shown["selection"]["start"]["line"].as_u64()), (b.as_str(), Some(3)));
    let args = std::fs::read_to_string(canonical.join("ctags.args")).unwrap();
    assert!(
        args.starts_with("--langdef=orgmode --langmap=orgmode:.org --regex-orgmode=/<<([^<>]+)>>/\\1/d,definition/ -f"),
        "{args}"
    );
    // No to making it again, yes to a new topic.
    let asked = open_at(&mut client, &uri, 20, json!({})).unwrap();
    let step = asked["input"]["context"].clone();
    let asked =
        open_at(&mut client, &uri, 20, json!({ "input": "n", "step": step["step"], "answers": step["answers"] }))
            .unwrap();
    assert_eq!(asked["input"]["prompt"], "Topic ‘topic’ not found; append to end of buffer?");
    let step = asked["input"]["context"].clone();
    open_at(&mut client, &uri, 20, json!({ "input": "y", "step": step["step"], "answers": step["answers"] })).unwrap();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the topic");
    assert_eq!(apply(text, &edits_of(edit).1), format!("{text}\n\n* <<Topic>>\n\n\n\n\n\n"));
    // `org-ctags-create-tags`: what ctags says is shown, as `shell-command`
    // shows it, also when it fails (Emacs's own ctags has no `--langdef`).
    let create = |client: &mut Client| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } });
        client.request("workspace/executeCommand", json!({ "command": "org.ctags.create", "arguments": [context] }))
    };
    assert_eq!(create(&mut client).unwrap()["message"], "(Shell command succeeded with no output)");
    std::fs::write(&program, "#!/bin/sh\necho \"ctags: unrecognized option '--langdef=orgmode'\" >&2\nexit 1\n")
        .unwrap();
    assert_eq!(create(&mut client).unwrap()["message"], "ctags: unrecognized option '--langdef=orgmode'");
    std::fs::write(&program, "#!/bin/sh\nexit 3\n").unwrap();
    assert_eq!(create(&mut client).unwrap()["message"], "(Shell command failed with code 3 and no output)");
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// `org-refile-copy` keeps the entry; `org-refile` with `C-u` goes to the
/// target, and with `C-u C-u` to where the last refile put its entry.
#[test]
fn copies_to_and_goes_to_refile_targets() {
    let mut options = clock();
    options["org_refile_targets"] = json!([{ "files": "current", "level": 1 }]);
    let mut client = Client::editor(options, None);
    let file = "file:///org/a.org";
    let text = "* Task\n* Inbox\n* Projects\n";
    client.open(file, text);
    let at = |line: u32, input: Option<&str>| {
        let mut context = json!({ "textDocument": { "uri": file }, "position": { "line": line, "character": 0 } });
        if let Some(input) = input {
            context["input"] = json!(input);
        }
        context
    };
    let asked = client
        .request("workspace/executeCommand", json!({ "command": "org.refile.copy", "arguments": [at(0, None)] }))
        .unwrap();
    assert_eq!(asked["input"]["prompt"], "Copy subtree \"Task\" to");
    client.received.clear();
    let done = client
        .request(
            "workspace/executeCommand",
            json!({ "command": "org.refile.copy", "arguments": [at(0, Some("Projects"))] }),
        )
        .unwrap();
    assert_eq!(done["message"], "Copy to \"Projects\" in file /org/a.org: done");
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the copy");
    let copied = apply(text, &edits_of(edit).1);
    assert_eq!(copied, "* Task\n* Inbox\n* Projects\n** Task\n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": file, "version": 2 }, "contentChanges": [{ "text": copied }] }),
    );
    let shown = |client: &mut Client, command: &str, context: Value| {
        client.received.clear();
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        client.settle();
        let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("a jump");
        show.params["selection"]["start"]["line"].as_u64().unwrap()
    };
    assert_eq!(shown(&mut client, "org.refile.goto", at(0, Some("Inbox"))), 1);
    assert_eq!(shown(&mut client, "org.refile.goto.last", at(0, None)), 3);
    client.shutdown();
}

/// `org-refile-allow-creating-parent-nodes` `confirm`: `P/New` makes `New`
/// under `P` once the user says yes, and the entry goes under it; a no
/// refiles nothing.
#[test]
fn creates_parent_nodes_to_refile_to() {
    let mut options = clock();
    options["org_refile_targets"] = json!([{ "files": "current", "maxlevel": 2 }]);
    options["org_refile_allow_creating_parent_nodes"] = json!("confirm");
    let mut client = Client::editor(options, None);
    let file = "file:///org/a.org";
    let text = "* Task\n* P\nbody\n";
    client.open(file, text);
    let refile = |client: &mut Client, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().unwrap() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [context] }));
        client.settle();
        result.unwrap()
    };
    let asked = refile(&mut client, json!({ "input": "P/New" }));
    assert_eq!(asked["input"]["prompt"], "Create new node \"New\"? ", "{asked}");
    let context = asked["input"]["context"].clone();
    assert_eq!(refile(&mut client, json!({ "input": "n", "answers": context["answers"] })), Value::Null);
    assert!(client.received.iter().all(|request| request.method != "workspace/applyEdit"));
    let done = refile(&mut client, json!({ "input": "y", "answers": context["answers"] }));
    assert_eq!(done["message"], "Refile to \"P/New\" in file /org/a.org: done", "{done}");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the refile");
    assert_eq!(apply(text, &edits_of(edit).1), "* P\nbody\n\n** New\n*** Task\n");
    client.shutdown();
}

/// A selection refiles the subtrees in it together (`Refile region to`);
/// one that is not whole subtrees is refused before anything is asked.
#[test]
fn refiles_the_subtrees_selected() {
    let mut options = clock();
    options["org_refile_targets"] = json!([{ "files": "current", "maxlevel": 2 }]);
    let mut client = Client::editor(options, None);
    let file = "file:///org/a.org";
    let text = "* Target\n* A\n** A1\n* B\n* C\n";
    client.open(file, text);
    let refile = |client: &mut Client, from: u32, to: u32, extra: Value| {
        let range = json!({ "start": { "line": from, "character": 0 }, "end": { "line": to, "character": 0 } });
        let mut context =
            json!({ "textDocument": { "uri": file }, "position": { "line": to, "character": 0 }, "range": range });
        for (key, value) in extra.as_object().unwrap() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [context] }));
        client.settle();
        result
    };
    let refused = refile(&mut client, 2, 4, json!({})).unwrap_err();
    assert!(refused.contains("The region is not a (sequence of) subtree(s)"), "{refused}");
    let asked = refile(&mut client, 1, 4, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Refile region to", "{asked}");
    let done = refile(&mut client, 1, 4, json!({ "input": "Target" })).unwrap();
    assert_eq!(done["message"], "Refile to \"Target\" in file /org/a.org: done", "{done}");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the refile");
    assert_eq!(apply(text, &edits_of(edit).1), "* Target\n** A\n*** A1\n** B\n* C\n");
    client.shutdown();
}

/// A diary sexp the agenda cannot read is Emacs's to evaluate
/// (`org-diary-sexp-entry`), for each day of the view, in a file of
/// `org_agenda_files`.
#[test]
fn diary_sexps_go_to_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("diary_sexps_go_to_emacs: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let directory = std::env::temp_dir().join(format!("org-lsp-diary-sexps-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("diary.org");
    let text = "* Days\n%%(cl-evenp (calendar-extract-day date)) Even day\n%%(error \"boom\") Never\n";
    std::fs::write(&path, text).unwrap();
    options["org_agenda_files"] = json!([path.display().to_string()]);
    let diary = format!("file://{}", path.display());
    let mut client = Client::editor(options, None);
    client.open(&diary, text);
    client.command("org.agenda.list", &diary, 0);
    let text = client.view_text(VIEW);
    let even: Vec<&str> = text.lines().filter(|line| line.contains("Even day")).collect();
    // Monday 18 to Sunday 24: the 18th, 20th, 22nd and 24th.
    assert_eq!(even.len(), 4, "{text}");
    assert!(!text.contains("Never"), "{text}");
    // A sexp that fails is left out, and what Org says of it said once,
    // not for each day.
    let said = |client: &Client| -> Vec<String> {
        client
            .notifications
            .iter()
            .filter(|notification| notification.method == "window/showMessage")
            .filter_map(|notification| notification.params["message"].as_str().map(str::to_string))
            .collect()
    };
    client.wait_until(|client| !said(client).is_empty());
    client.command("org.agenda.list", &diary, 0);
    client.settle();
    let said = said(&client);
    assert_eq!(said.len(), 1, "{said:?}");
    let bad = format!("Bad sexp at line 3 in {}: (let ((entry Never)", path.display());
    assert!(said[0].starts_with(&bad), "{said:?}");
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// Unlike Emacs, which has no agenda without `org-agenda-files`, a file that
/// is an agenda file only because it is open (or in the workspace folder)
/// has its Lisp diary sexps left out, not sent to Emacs, and the agenda
/// says so once; the native ones are read as before.
#[test]
fn diary_sexps_of_files_merely_open_are_not_evaluated() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("diary_sexps_of_files_merely_open_are_not_evaluated: no Emacs, skipped");
        return;
    }
    let directory = std::env::temp_dir().join(format!("org-lsp-diary-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let marker = directory.join("ran");
    let path = directory.join("notes.org");
    let text = format!(
        "* Days\n%%(progn (write-region \"\" nil {:?}) t) Lisp ran\n%%(diary-float t 1 1) Native\n",
        marker.display().to_string()
    );
    std::fs::write(&path, &text).unwrap();
    let uri = format!("file://{}", path.display());
    let said = |client: &Client| -> Vec<String> {
        client
            .notifications
            .iter()
            .filter(|notification| notification.method == "window/showMessage")
            .filter_map(|notification| notification.params["message"].as_str().map(str::to_string))
            .collect()
    };
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    // Open, no agenda files.
    let mut client = Client::editor(options.clone(), None);
    client.open(&uri, &text);
    client.command("org.agenda.list", &uri, 0);
    let view = client.view_text(VIEW);
    assert!(!view.contains("Lisp ran"), "{view}");
    assert!(!marker.exists());
    let told = format!(
        "Lisp diary sexps in {} not evaluated: it is no file of org_agenda_files",
        std::fs::canonicalize(&path).unwrap().display()
    );
    assert_eq!(said(&client), std::slice::from_ref(&told));
    // Said once.
    client.command("org.agenda.list", &uri, 0);
    client.settle();
    assert_eq!(said(&client), [told]);
    client.shutdown();
    // In the workspace folder, without `org_agenda_files`: the same.
    let mut client = Client::editor(options.clone(), Some(&format!("file://{}", directory.display())));
    client.command("org.agenda.list", &uri, 0);
    assert!(!client.view_text(VIEW).contains("Lisp ran"));
    assert!(!marker.exists());
    client.shutdown();
    // Named in `org_agenda_files`: Emacs evaluates it.
    options["org_agenda_files"] = json!([path.display().to_string()]);
    let mut client = Client::editor(options, None);
    client.open(&uri, &text);
    client.command("org.agenda.list", &uri, 0);
    let view = client.view_text(VIEW);
    assert!(view.contains("Lisp ran"), "{view}");
    assert!(marker.exists());
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// The `%(…)` of `org-agenda-prefix-format` are Emacs's to evaluate, in
/// the entry's file as the editor has it, with the format's variables
/// bound. The lines are those of Emacs's `org-todo-list` with the same file
/// and format. A form that fails, which stops Org's agenda, is said, and
/// its field left empty.
#[test]
fn prefix_forms_go_to_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("prefix_forms_go_to_emacs: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    let mut config = String::new();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config.push_str(&format!("(add-to-list 'load-path {dir:?})"));
    }
    config.push_str(
        r#"(defun my/x () (if (org-entry-get nil "FAIL") (error "No X here") (concat "<" (org-entry-get nil "X") ">")))"#,
    );
    options["emacs_config"] = json!(config);
    options["org_agenda_prefix_format"] =
        json!({ "todo": r#" %-8:c%-5(org-entry-get nil "X")|%(concat category "/" level)|%(my/x)| "# });
    let mut client = Client::editor(options, None);
    let uri = "file:///org/work.org";
    let text = "* TODO Write report\n:PROPERTIES:\n:X: 7\n:END:\n** TODO Sub task\n";
    client.open(uri, text);
    client.command("org.agenda.todos", uri, 0);
    // The view shows at once; what Emacs makes of the forms comes after.
    client.wait_until(|client| client.view_text(VIEW).contains("<7>"));
    expect![[r#"
        Global list of TODO items of type: ALL
         work:   7    |work/ |<7>| TODO Write report
         work:   nil  |work/  |<>| TODO Sub task
    "#]]
    .assert_eq(&client.view_text(VIEW));

    // An edit the editor has not saved: Emacs sees it, and the form that
    // fails is said, once.
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": text.replace(":X: 7", ":X: 8\n:FAIL: t") }],
        }),
    );
    client.command("org.agenda.todos", uri, 0);
    client.wait_until(|client| client.view_text(VIEW).contains("|work/ ||"));
    client.command("org.agenda.todos", uri, 0);
    client.wait_until(|client| client.view_text(VIEW).contains("|work/ ||"));
    expect![[r#"
        Global list of TODO items of type: ALL
         work:   8    |work/ || TODO Write report
         work:   nil  |work/  |<>| TODO Sub task
    "#]]
    .assert_eq(&client.view_text(VIEW));
    let said: Vec<&str> = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "window/showMessage")
        .filter_map(|notification| notification.params["message"].as_str())
        .collect();
    assert_eq!(said, ["No X here"]);
    client.shutdown();
}

/// Without Emacs, the `%(…)` of the prefix formats stay empty, their
/// width kept, and the agenda says why once.
#[test]
fn prefix_forms_without_emacs_stay_empty() {
    let mut options = clock();
    options["emacs"] = json!("/nonexistent/emacs");
    options["org_agenda_prefix_format"] = json!({ "todo": r#" %-8:c%-5(org-entry-get nil "X")|"# });
    let mut client = Client::editor(options, None);
    let uri = "file:///org/work.org";
    client.open(uri, "* TODO Write report\n");
    let said = |client: &mut Client| {
        client.notifications.iter().filter(|notification| notification.method == "window/showMessage").count()
    };
    client.command("org.agenda.todos", uri, 0);
    client.wait_until(|client| said(client) > 0);
    client.command("org.agenda.todos", uri, 0);
    client.settle();
    expect![[r#"
        Global list of TODO items of type: ALL
         work:        |TODO Write report
    "#]]
    .assert_eq(&client.view_text(VIEW));
    let said: Vec<&str> = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "window/showMessage")
        .filter_map(|notification| notification.params["message"].as_str())
        .collect();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("org-agenda-prefix-format: "), "{said:?}");
    client.shutdown();
}

/// `org-agenda-to-appt`: Emacs's `appt.el` takes today's entries with a
/// time, those done aside, from the files as the editor has them, and the
/// server checks them each minute as its timer would, saying what the
/// appointment window shows.
#[test]
fn appointments_go_to_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("appointments_go_to_emacs: no Emacs, skipped");
        return;
    }
    let now = chrono::Local::now();
    // In five minutes, within the twelve `appt-message-warning-time`
    // warns ahead.
    let soon = now + chrono::Duration::minutes(5);
    if soon.date_naive() != now.date_naive() {
        eprintln!("appointments_go_to_emacs: too close to midnight, skipped");
        return;
    }
    let today = now.format("%Y-%m-%d %a").to_string();
    let time = soon.format("%H:%M").to_string();
    let mut options = json!({ "clock": { "today": now.format("%Y-%m-%d").to_string(), "minute": 0.5 } });
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    // On disk, nothing yet: the editor's text is what counts.
    let file = workspace("appt").join("appt.org");
    std::fs::write(&file, "* Undated\n").unwrap();
    let uri = format!("file://{}", file.display());
    let mut client = Client::editor(options, None);
    client.open(&uri, &format!("* Meeting\n<{today} {time}>\n* DONE Finished\n<{today} {time}>\n* Undated\n"));
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } });
    let result =
        client.request("workspace/executeCommand", json!({ "command": "org.agenda.appt", "arguments": [context] }));
    assert_eq!(result.unwrap()["message"], json!("Added 1 event for today"));
    // The first check, half a second on.
    let shown = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|notification| notification.method == "window/showMessage")
            .filter_map(|notification| notification.params["message"].as_str().map(str::to_string))
            .find(|message| message.starts_with("Appointment"))
    };
    let start = std::time::Instant::now();
    while shown(&client).is_none() && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        client.settle();
    }
    let message = shown(&client).expect("an appointment is shown");
    assert!(
        message.starts_with("Appointment in ") && message.ends_with(&format!(" minutes: {time} Meeting")),
        "{message}"
    );
    client.shutdown();
}

/// `file+function` and `function` targets: Emacs runs the function, and
/// the capture goes where it leaves the point, under the headline there.
#[test]
fn captures_where_a_function_says() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("captures_where_a_function_says: no Emacs, skipped");
        return;
    }
    let directory = workspace("capture-function");
    let other = directory.join("other.org");
    std::fs::write(&other, "* X\n").unwrap();
    let mut config = format!(
        "(defun my-find () (goto-char (point-min)) (re-search-forward \"^\\\\* B\")) \
         (defun my-go () (set-buffer (find-file-noselect {:?})) (goto-char (point-min)))",
        other.display().to_string()
    );
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config = format!("(add-to-list 'load-path {dir:?}) {config}");
    }
    let mut options = clock();
    options["emacs_config"] = json!(config);
    options["org_capture_templates"] = json!([
        { "key": "f", "description": "File function", "target": ["file+function", "/org/home.org", "my-find"],
          "template": "* Captured", "immediate_finish": true },
        { "key": "g", "description": "Function", "target": ["function", "my-go"],
          "template": "* Elsewhere", "immediate_finish": true },
    ]);
    let mut client = Client::editor(options, None);
    let mut home = "* A\n* B\n* C\n".to_string();
    client.open("file:///org/home.org", &home);
    let capture = |client: &mut Client, key: &str| {
        let context = json!({ "textDocument": { "uri": "file:///org/home.org" }, "position": { "line": 0, "character": 0 }, "input": key });
        client.received.clear();
        client
            .request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] }))
            .unwrap();
        client.settle();
    };
    capture(&mut client, "f");
    apply_received(&mut client, "file:///org/home.org", &mut home);
    assert_eq!(home, "* A\n* B\n** Captured\n* C\n");
    capture(&mut client, "g");
    let other_uri = format!("file://{}", other.display());
    let edit = client
        .received
        .iter()
        .find(|request| request.method == "workspace/applyEdit" && edits_of(request).0 == other_uri)
        .expect("the capture in the file the function visited");
    assert_eq!(apply("* X\n", &edits_of(edit).1), "* X\n** Elsewhere\n");
    client.shutdown();
}

/// `org_refile_target_verify_function`: Emacs decides at each headline;
/// one that moves the point past a subtree leaves its children out.
#[test]
fn refile_targets_pass_a_function_of_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("refile_targets_pass_a_function_of_emacs: no Emacs, skipped");
        return;
    }
    let mut config = "(defun my-skip () (if (string= (org-get-heading t t t t) \"Skip\") \
                      (progn (org-end-of-subtree t t) nil) t))"
        .to_string();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config = format!("(add-to-list 'load-path {dir:?}) {config}");
    }
    let mut options = clock();
    options["emacs_config"] = json!(config);
    options["org_refile_targets"] = json!([{ "files": "current", "maxlevel": 2 }]);
    options["org_refile_target_verify_function"] = json!("my-skip");
    let mut client = Client::editor(options, None);
    let file = "file:///org/a.org";
    client.open(file, "* Task\n* Skip\n** Inside\n* After\n");
    let context = json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 0 } });
    let asked =
        client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [context] })).unwrap();
    let names: Vec<&str> =
        asked["input"]["choices"].as_array().unwrap().iter().map(|choice| choice["key"].as_str().unwrap()).collect();
    assert_eq!(names, ["Task", "After"], "{asked}");
    client.shutdown();
}

/// An `attachment:` link opens the file in the entry's attachment
/// directory, as Emacs finds it (`org-attach-expand`).
#[test]
fn follows_attachment_links() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("follows_attachment_links: no Emacs, skipped");
        return;
    }
    let directory = workspace("attachment-links");
    let attached = directory.join("data").join("ab").join("cdef");
    std::fs::create_dir_all(&attached).unwrap();
    std::fs::write(attached.join("doc.txt"), "attached\n").unwrap();
    let file = directory.join("notes.org");
    let text = "* Task :ATTACH:\n:PROPERTIES:\n:ID:       abcdef\n:END:\nSee [[attachment:doc.txt]]\n";
    std::fs::write(&file, text).unwrap();
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": 8 } });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] })).unwrap();
    client.settle();
    let shown =
        client.received.iter().find(|request| request.method == "window/showDocument").expect("a document shown");
    assert_eq!(shown.params["uri"], format!("file://{}", attached.join("doc.txt").display()), "{shown:?}");
    client.shutdown();
}

/// In a workspace the editor does not trust (`workspace_trusted: false`,
/// VS Code's Restricted Mode), nothing from the files runs: `shell:` and
/// `elisp:` links, `org-file-apps` commands, code blocks and exports are
/// refused before anything is asked or run; plain links still open.
#[test]
fn runs_nothing_from_an_untrusted_workspace() {
    let directory = workspace("untrusted");
    std::fs::write(directory.join("notes.txt"), "notes\n").unwrap();
    let file = directory.join("index.org");
    let text = "[[shell:touch ran]] [[elisp:(ignore)]] [[file:notes.txt]] [[https://orgmode.org]]\n\
                #+begin_src sh\ntouch ran\n#+end_src\n";
    std::fs::write(&file, text).unwrap();
    let mut options = clock();
    options["org_link_shell_skip_confirm_regexp"] = json!(".");
    options["org_file_apps"] = json!([["txt", "touch ran"]]);
    options["workspace_trusted"] = json!(false);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let run = |client: &mut Client, command: &str, line: u32, character: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } });
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
    };
    let refused = |what: &str| Err(format!("{what} are off in Restricted Mode: trust the workspace to run them"));
    assert_eq!(run(&mut client, "org.open", 0, 3), refused("shell: links"));
    assert_eq!(run(&mut client, "org.open", 0, 25), refused("elisp: links"));
    assert_eq!(run(&mut client, "org.open", 0, 45), refused("org-file-apps commands"));
    assert_eq!(run(&mut client, "org.babel.execute", 2, 0), refused("Code blocks"));
    assert_eq!(run(&mut client, "org.babel.execute.buffer", 2, 0), refused("Code blocks"));
    assert_eq!(run(&mut client, "org.checkbox.toggle", 1, 2), refused("Code blocks"));
    assert_eq!(run(&mut client, "org.export.dispatch", 0, 0), refused("Exports"));
    // A link that runs nothing still opens.
    client.received.clear();
    run(&mut client, "org.open", 0, 70).unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["uri"], "https://orgmode.org");
    client.shutdown();
    assert!(!directory.join("ran").exists(), "something ran");
}

/// `org-file-apps`: a command of its runs with the file in place of `%s`
/// (`Running ...done`), `C-u` opens the file in the editor anyway, and a
/// PDF goes to the system's application.
#[test]
fn opens_files_as_org_file_apps_says() {
    let directory = workspace("file-apps");
    std::fs::write(directory.join("notes.txt"), "notes\n").unwrap();
    std::fs::write(directory.join("paper.pdf"), "%PDF\n").unwrap();
    let file = directory.join("index.org");
    let text = "[[file:notes.txt]] [[./paper.pdf]] [[file:missing.txt]]\n";
    std::fs::write(&file, text).unwrap();
    let mut options = clock();
    options["org_file_apps"] = json!([["txt", "cp %s copied.txt"], ["\\.pdf\\'", "default"]]);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let open = |client: &mut Client, character: u32, count: Option<i64>| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": character } });
        if let Some(count) = count {
            context["count"] = json!(count);
        }
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
        client.settle();
        result
    };

    let notes = directory.join("notes.txt");
    let result = open(&mut client, 3, None).unwrap();
    // The path as `shell-quote-argument` quotes it: no character of it needs it.
    assert_eq!(result["message"], format!("Running cp {} copied.txt...done", notes.display()));
    assert!(!client.received.iter().any(|request| request.method == "window/showDocument"));
    let copied = directory.join("copied.txt");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !copied.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(std::fs::read_to_string(&copied).unwrap(), "notes\n");

    open(&mut client, 3, Some(4)).unwrap();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["uri"], format!("file://{}", notes.display()));
    assert!(shown.params["external"].as_bool() != Some(true), "{shown:?}");

    open(&mut client, 22, None).unwrap();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["uri"], format!("file://{}", directory.join("paper.pdf").display()));
    assert_eq!(shown.params["external"], true);

    let missing = open(&mut client, 40, None).unwrap_err();
    assert_eq!(missing, format!("No such file: {}", directory.join("missing.txt").display()));
    client.shutdown();
}

/// Unlike Emacs, a file the system's application would run (`file+sys:`,
/// `C-u C-u`) is asked about first: a script or program by its name, or a
/// file that may be executed. No opens nothing, yes opens it, and a yes to
/// one file is not one to another. Other files open at once.
#[test]
fn asks_before_the_system_opens_a_program() {
    let directory = workspace("system-programs");
    let file = directory.join("links.org");
    std::fs::write(directory.join("paper.pdf"), "pdf").unwrap();
    std::fs::write(directory.join("setup.bat"), "echo").unwrap();
    std::fs::write(directory.join("tool"), "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.join("tool"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let text = "[[file+sys:setup.bat]] [[file+sys:paper.pdf]] [[file:tool]] [[file+sys:Run.SH]]\n";
    std::fs::write(&file, text).unwrap();
    let mut client = Client::editor(clock(), None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let open = |client: &mut Client, character: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": character } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
        client.settle();
        result
    };
    let shown = |client: &Client| {
        client
            .received
            .iter()
            .find(|request| request.method == "window/showDocument")
            .map(|request| request.params["uri"].as_str().unwrap().to_string())
    };
    let named = |name: &str| directory.join(name).display().to_string();
    let asked = open(&mut client, 3, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], format!("Open {} with the system, which may run it? ", named("setup.bat")));
    assert_eq!(asked["input"]["context"]["program"], named("setup.bat"));
    assert_eq!(shown(&client), None);
    let mut answer = asked["input"]["context"].clone();
    answer["input"] = json!("n");
    assert_eq!(open(&mut client, 3, answer.clone()), Err("Abort".to_string()));
    assert_eq!(shown(&client), None);
    answer["input"] = json!("y");
    open(&mut client, 3, answer.clone()).unwrap();
    assert_eq!(shown(&client), Some(format!("file://{}", named("setup.bat"))));
    // The yes to that file is not one to another.
    assert_eq!(open(&mut client, 70, answer), Err("The link changed after the question: not opened".to_string()));
    assert_eq!(shown(&client), None);
    // Not a program: opened at once.
    open(&mut client, 26, json!({})).unwrap();
    assert_eq!(shown(&client), Some(format!("file://{}", named("paper.pdf"))));
    // `C-u C-u` on a file that may be executed.
    #[cfg(unix)]
    {
        let asked = open(&mut client, 50, json!({ "count": 16 })).unwrap();
        assert_eq!(asked["input"]["prompt"], format!("Open {} with the system, which may run it? ", named("tool")));
        // In the editor, with `C-u`: not asked.
        open(&mut client, 50, json!({ "count": 4 })).unwrap();
        assert_eq!(shown(&client), Some(format!("file://{}", named("tool"))));
    }
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// `org-open-non-existing-files`: a file that is not there is given to
/// its program all the same.
#[test]
fn opens_files_that_are_not_there_when_told_to() {
    let directory = workspace("file-apps-missing");
    let file = directory.join("index.org");
    let text = "[[file:missing.txt]]\n";
    std::fs::write(&file, text).unwrap();
    let mut options = clock();
    options["org_file_apps"] = json!([["txt", "true %s"]]);
    options["org_open_non_existing_files"] = json!(true);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 3 } });
    let result =
        client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] })).unwrap();
    assert_eq!(result["message"], format!("Running true {}...done", directory.join("missing.txt").display()));
    client.shutdown();
}

/// `org-open-directory-means-index-dot-org`: a link to a directory shows
/// its `index.org`.
#[test]
fn opens_the_index_of_a_directory_when_told_to() {
    let directory = workspace("file-apps-index");
    std::fs::create_dir_all(directory.join("wiki")).unwrap();
    std::fs::write(directory.join("wiki/index.org"), "* Wiki\n").unwrap();
    let file = directory.join("notes.org");
    let text = "[[file:wiki]]\n";
    std::fs::write(&file, text).unwrap();
    let mut options = clock();
    options["org_open_directory_means_index_dot_org"] = json!(true);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, text);
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 3 } });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] })).unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["uri"], format!("file://{}", directory.join("wiki/index.org").display()));
    client.shutdown();
}

/// `org-edit-special` (`C-c '`): a code block in a file of its own, its
/// text as Org's edit buffer has it; each save of the file writes it back
/// as Org does (`org-edit-src-save`), and the Org file is saved. At
/// `#+INCLUDE:`, the file included is shown.
#[test]
fn edits_blocks_in_files_of_their_own() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("edits_blocks_in_files_of_their_own: no Emacs, skipped");
        return;
    }
    let directory = workspace("edit-special");
    let file = directory.join("notes.org");
    let mut text =
        "* Code\n  #+begin_src python\n    x = 1\n    ,* not a heading\n  #+end_src\n#+INCLUDE: \"work.org\"\n"
            .to_string();
    std::fs::write(&file, &text).unwrap();
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, &text);
    let run = |client: &mut Client, line: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 4 } });
        client.received.clear();
        client
            .request("workspace/executeCommand", json!({ "command": "org.edit.special", "arguments": [context] }))
            .unwrap();
        client.settle();
        let shown =
            client.received.iter().find(|request| request.method == "window/showDocument").expect("a file shown");
        shown.params["uri"].as_str().unwrap().to_string()
    };
    let edited = PathBuf::from(run(&mut client, 2).strip_prefix("file://").unwrap());
    assert!(edited.ends_with("notes-edit.py"), "{}", edited.display());
    assert_eq!(std::fs::read_to_string(&edited).unwrap(), "x = 1\n* not a heading\n");
    // Saved: written back, indented and escaped as Org writes it.
    let save = |client: &mut Client, text: &mut String, content: &str| {
        client.received.clear();
        client.notifications.clear();
        std::fs::write(&edited, content).unwrap();
        let start = std::time::Instant::now();
        while !client.received.iter().any(|request| request.method == "workspace/applyEdit")
            && start.elapsed() < std::time::Duration::from_secs(10)
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
            client.settle();
        }
        apply_received(client, &uri, text);
        let saved = client
            .notifications
            .iter()
            .any(|notification| notification.method == "org-lsp/save" && notification.params["uris"][0] == json!(uri));
        assert!(saved, "{:?}", client.notifications);
    };
    save(&mut client, &mut text, "x = 2\n* still not a heading\n");
    assert_eq!(
        text,
        "* Code\n  #+begin_src python\n    x = 2\n    ,* still not a heading\n  #+end_src\n#+INCLUDE: \"work.org\"\n"
    );
    // Again: the block as it is now.
    save(&mut client, &mut text, "y = 3\n");
    assert_eq!(text, "* Code\n  #+begin_src python\n    y = 3\n  #+end_src\n#+INCLUDE: \"work.org\"\n");
    // The same block again: the same file.
    assert_eq!(run(&mut client, 2), format!("file://{}", edited.display()));
    assert_eq!(run(&mut client, 4), format!("file://{}", directory.join("work.org").display()));
    client.shutdown();

    // `org-src-content-indentation` 0 (here by its old name,
    // `org_edit_src_content_indentation`): the code is written back at the
    // block's own column.
    let flush = directory.join("flush.org");
    let mut text = "* Code\n  #+begin_src python\n    x = 1\n  #+end_src\n".to_string();
    std::fs::write(&flush, &text).unwrap();
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    options["org_edit_src_content_indentation"] = json!(0);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", flush.display());
    client.open(&uri, &text);
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": 4 } });
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.edit.special", "arguments": [context] }))
        .unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("a file shown");
    let edited = PathBuf::from(shown.params["uri"].as_str().unwrap().strip_prefix("file://").unwrap());
    client.received.clear();
    std::fs::write(&edited, "y = 2\n").unwrap();
    let start = std::time::Instant::now();
    while !client.received.iter().any(|request| request.method == "workspace/applyEdit")
        && start.elapsed() < std::time::Duration::from_secs(10)
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
        client.settle();
    }
    apply_received(&mut client, &uri, &mut text);
    assert_eq!(text, "* Code\n  #+begin_src python\n  y = 2\n  #+end_src\n");
    client.shutdown();
}

/// `C-c '` on a table: its formulas, one by line (`org-table-edit-formulas`);
/// saving the file installs them (`org-table-fedit-finish`).
#[test]
fn edits_table_formulas_in_a_file() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("edits_table_formulas_in_a_file: no Emacs, skipped");
        return;
    }
    let directory = workspace("edit-formulas");
    let file = directory.join("table.org");
    let mut text = "* T\n| a | b | c |\n|---+---+---|\n| 1 | 2 |   |\n#+TBLFM: $3=$1+$2\n\nAfter\n".to_string();
    std::fs::write(&file, &text).unwrap();
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, &text);
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 3, "character": 2 } });
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.edit.special", "arguments": [context] }))
        .unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("a file shown");
    let edited = PathBuf::from(shown.params["uri"].as_str().unwrap().strip_prefix("file://").unwrap());
    assert!(edited.ends_with("table-edit.txt"), "{}", edited.display());
    assert_eq!(std::fs::read_to_string(&edited).unwrap(), "# Column Formulas\n$3 = $1+$2\n");
    client.received.clear();
    std::fs::write(&edited, "# Column Formulas\n$3 = $1*$2\n@2$1 = 5\n").unwrap();
    let start = std::time::Instant::now();
    while !client.received.iter().any(|request| request.method == "workspace/applyEdit")
        && start.elapsed() < std::time::Duration::from_secs(10)
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
        client.settle();
    }
    apply_received(&mut client, &uri, &mut text);
    assert_eq!(text, "* T\n| a | b | c |\n|---+---+---|\n| 1 | 2 |   |\n#+TBLFM: $3=$1*$2::@2$1=5\n\nAfter\n");
    // `C-c \``: the field at the cursor; saved twice, the table realigned
    // each time.
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 3, "character": 2 } });
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.table.edit.field", "arguments": [context] }))
        .unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("a file shown");
    let field = PathBuf::from(shown.params["uri"].as_str().unwrap().strip_prefix("file://").unwrap());
    assert!(field.ends_with("table-edit.org"), "{}", field.display());
    assert_eq!(std::fs::read_to_string(&field).unwrap(), "#\n# Edit field @2$1 and finish with C-c C-c\n#\n1");
    for (content, row) in [("#\none\nhundred", "| one hundred | 2 |   |"), ("1000", "| 1000 | 2 |   |")] {
        client.received.clear();
        std::fs::write(&field, content).unwrap();
        let start = std::time::Instant::now();
        while !client.received.iter().any(|request| request.method == "workspace/applyEdit")
            && start.elapsed() < std::time::Duration::from_secs(10)
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
            client.settle();
        }
        apply_received(&mut client, &uri, &mut text);
        assert_eq!(text.lines().nth(3), Some(row), "{text}");
    }
    client.shutdown();
}

/// `org-crypt`: the entry's text encrypted for `org-crypt-key`, and back,
/// by Emacs and GnuPG.
#[test]
fn encrypts_and_decrypts_entries() {
    let found = |program: &str| {
        std::process::Command::new(program).arg("--version").output().is_ok_and(|out| out.status.success())
    };
    if !found("emacs") {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("encrypts_and_decrypts_entries: no Emacs, skipped");
        return;
    }
    if !found("gpg") {
        eprintln!("encrypts_and_decrypts_entries: no GnuPG, skipped");
        return;
    }
    // A key without a passphrase, in a home of its own (short: gpg-agent's
    // socket is in it).
    let home = PathBuf::from(format!("/tmp/olg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let made = std::process::Command::new("gpg")
        .env("GNUPGHOME", &home)
        .args(["--batch", "--passphrase", "", "--quick-gen-key", "org-lsp@example.org", "default", "default", "never"])
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let directory = workspace("crypt");
    let file = directory.join("secret.org");
    let mut text = "* Secret :crypt:\nThe plan.\n* Other\n".to_string();
    std::fs::write(&file, &text).unwrap();
    let mut config = format!(
        "(setenv \"GNUPGHOME\" {:?}) (setq org-crypt-key \"org-lsp@example.org\") \
         (require 'org-crypt) (org-crypt-use-before-save-magic)",
        home.display().to_string()
    );
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config = format!("(add-to-list 'load-path {dir:?}) {config}");
    }
    let mut options = clock();
    options["emacs_config"] = json!(config);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, &text);
    let run = |client: &mut Client, text: &mut String, command: &str| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 2 } });
        client.received.clear();
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        let start = std::time::Instant::now();
        while !client.received.iter().any(|request| request.method == "workspace/applyEdit")
            && start.elapsed() < std::time::Duration::from_secs(20)
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
            client.settle();
        }
        apply_received(client, &uri, text);
    };
    run(&mut client, &mut text, "org.crypt.encrypt");
    assert!(text.starts_with("* Secret :crypt:\n-----BEGIN PGP MESSAGE-----\n"), "{text}");
    assert!(text.ends_with("-----END PGP MESSAGE-----\n* Other\n") && !text.contains("The plan"), "{text}");
    run(&mut client, &mut text, "org.crypt.decrypt");
    assert_eq!(text, "* Secret :crypt:\nThe plan.\n* Other\n");
    // `org-crypt-use-before-save-magic`: encrypted before it is saved.
    let saving = json!({ "textDocument": { "uri": uri }, "reason": 1 });
    let edits = client.request("textDocument/willSaveWaitUntil", saving).unwrap();
    let encrypted = apply(&text, edits.as_array().unwrap());
    assert!(encrypted.starts_with("* Secret :crypt:\n-----BEGIN PGP MESSAGE-----\n"), "{encrypted}");
    client.shutdown();
    let _ = std::process::Command::new("gpgconf").env("GNUPGHOME", &home).args(["--kill", "gpg-agent"]).output();
    let _ = std::fs::remove_dir_all(&home);
}

/// Column view (`org-columns`), through Emacs: what it shows over the
/// headlines, for the editor to draw, and its keys on the column picked.
#[test]
fn shows_column_view() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("shows_column_view: no Emacs, skipped");
        return;
    }
    let directory = workspace("columns");
    let file = directory.join("columns.org");
    let mut text =
        "#+COLUMNS: %25ITEM %TODO %Effort{:}\n* TODO Project\n** DONE A\n:PROPERTIES:\n:Effort: 1:00\n:END:\n\
                    ** B\n:PROPERTIES:\n:Effort: 0:30\n:END:\n"
            .to_string();
    std::fs::write(&file, &text).unwrap();
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, &text);
    // Runs a command at `line`, on `column`; what column view shows then.
    let run = |client: &mut Client, text: &mut String, command: &str, line: u32, extra: Value| -> Value {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().unwrap() {
            context[key] = value.clone();
        }
        client.received.clear();
        client.notifications.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        if result.get("input").is_some() {
            return result;
        }
        let start = std::time::Instant::now();
        let shown = |client: &Client| {
            client
                .notifications
                .iter()
                .rev()
                .find(|note| note.method == "org-lsp/columns")
                .map(|note| note.params.clone())
        };
        while shown(client).is_none() && start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(50));
            client.settle();
        }
        apply_received(client, &uri, text);
        shown(client).expect("column view shown")
    };
    let view = run(&mut client, &mut text, "org.columns", 0, json!({}));
    assert_eq!(view["header"], "ITEM                      | TODO | Effort |");
    assert_eq!(
        view["lines"],
        json!([
            [1, "* Project                 | TODO | 1:30   |", ["Project", "TODO", "1:30"]],
            [2, "** A                      | DONE | 1:00   |", ["A", "DONE", "1:00"]],
            [6, "** B                      |      | 0:30   |", ["B", "", "0:30"]],
        ])
    );
    assert_eq!(view["columns"][2], json!({ "key": "EFFORT", "title": "Effort", "width": 6 }));
    // `n` on the TODO column of `B`: its next state.
    let view = run(&mut client, &mut text, "org.columns.next", 6, json!({ "column": 1 }));
    assert_eq!(view["lines"][2][1], "** B                      | TODO | 0:30   |");
    assert!(text.contains("** TODO B\n"), "{text}");
    // `e` on its effort asks for the value first.
    let asked = run(&mut client, &mut text, "org.columns.edit", 6, json!({ "column": 2 }));
    assert_eq!(asked["input"], json!({ "kind": "text", "prompt": "Edit: ", "value": "0:30" }));
    let view = run(&mut client, &mut text, "org.columns.edit", 6, json!({ "column": 2, "input": "2:00" }));
    assert_eq!(view["lines"][0][1], "* Project                 | TODO | 3:00   |");
    // `q`: off.
    let view = run(&mut client, &mut text, "org.columns.quit", 6, json!({ "column": 0 }));
    assert_eq!(view["lines"], Value::Null);
    client.shutdown();
}

/// Narrowing (`C-x n s`, `C-x n b`): the subtree or the block at the
/// cursor in a file of its own, written back as it is each time it is
/// saved, and the Org file saved.
#[test]
fn narrows_to_a_subtree_in_a_file_of_its_own() {
    let directory = workspace("narrow");
    let file = directory.join("narrow.org");
    let mut text = "* A\nbefore\n* B\nbody\n#+begin_src sh\nls\n#+end_src\n** C\n* D\n".to_string();
    std::fs::write(&file, &text).unwrap();
    let mut client = Client::editor(clock(), None);
    let uri = format!("file://{}", file.display());
    client.open(&uri, &text);
    let run = |client: &mut Client, command: &str, line: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 1 } });
        client.received.clear();
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        client.settle();
        let shown =
            client.received.iter().find(|request| request.method == "window/showDocument").expect("a file shown");
        PathBuf::from(shown.params["uri"].as_str().unwrap().strip_prefix("file://").unwrap())
    };
    let narrowed = run(&mut client, "org.narrow.subtree", 3);
    assert!(narrowed.ends_with("narrow-narrowed.org"), "{}", narrowed.display());
    assert_eq!(std::fs::read_to_string(&narrowed).unwrap(), "* B\nbody\n#+begin_src sh\nls\n#+end_src\n** C\n");
    let save = |client: &mut Client, text: &mut String, content: &str| {
        client.received.clear();
        client.notifications.clear();
        std::fs::write(&narrowed, content).unwrap();
        let start = std::time::Instant::now();
        while !client.received.iter().any(|request| request.method == "workspace/applyEdit")
            && start.elapsed() < std::time::Duration::from_secs(10)
        {
            std::thread::sleep(std::time::Duration::from_millis(100));
            client.settle();
        }
        apply_received(client, &uri, text);
        assert!(client.notifications.iter().any(|note| note.method == "org-lsp/save"), "{:?}", client.notifications);
    };
    save(&mut client, &mut text, "* B\nnew body\n** C\n");
    assert_eq!(text, "* A\nbefore\n* B\nnew body\n** C\n* D\n");
    // Changed above it in the meantime: found again where it moved.
    text = format!("* Z\n{text}");
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    save(&mut client, &mut text, "* B\nnewer\n");
    assert_eq!(text, "* Z\n* A\nbefore\n* B\nnewer\n* D\n");
    // A block.
    text = "* A\n#+begin_quote\nwise\n#+end_quote\nafter\n".to_string();
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    let block = run(&mut client, "org.narrow.block", 2);
    assert_eq!(std::fs::read_to_string(&block).unwrap(), "#+begin_quote\nwise\n#+end_quote\n");
    // `C-x n w` in the narrowed file: written back as the editor has it,
    // unsaved, and closed.
    let block_uri = format!("file://{}", block.display());
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": block_uri, "languageId": "org", "version": 1,
            "text": "#+begin_quote\nwiser\n#+end_quote\n" } }),
    );
    let context = json!({ "textDocument": { "uri": block_uri }, "position": { "line": 0, "character": 0 } });
    client.received.clear();
    let widened = client
        .request("workspace/executeCommand", json!({ "command": "org.narrow.widen", "arguments": [context] }))
        .unwrap();
    assert_eq!(widened, json!({ "close": block_uri }));
    client.settle();
    apply_received(&mut client, &uri, &mut text);
    assert_eq!(text, "* A\n#+begin_quote\nwiser\n#+end_quote\nafter\n");
    assert!(!block.exists());
    // An editor saving it before closing it: removed again once closed.
    std::fs::write(&block, "#+begin_quote\nwiser\n#+end_quote\n").unwrap();
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": block_uri } }));
    client.settle();
    assert!(!block.exists());
    // Not narrowed any more: nothing to widen.
    let context = json!({ "textDocument": { "uri": block_uri }, "position": { "line": 0, "character": 0 } });
    assert!(client
        .request("workspace/executeCommand", json!({ "command": "org.narrow.widen", "arguments": [context] }))
        .is_err());
    client.shutdown();
}

fn workspace(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("org-lsp-agenda-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("work.org"), WORK).unwrap();
    std::fs::write(root.join("sub/home.org"), HOME).unwrap();
    std::fs::write(root.join("notes.txt"), "* TODO not an Org file\n").unwrap();
    root
}

/// The folder reached through a link, the file opened by its own path:
/// the agenda takes the editor's text of it, unsaved entry and all.
#[cfg(unix)]
#[test]
fn knows_an_open_file_reached_through_a_link() {
    let root = workspace("linked");
    let link = root.with_file_name(format!("{}-link", root.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let mut client = Client::editor(clock(), Some(&format!("file://{}", link.display())));
    client.open(&format!("file://{}/work.org", root.display()), &format!("{WORK}* TODO Unsaved\n"));
    client.command("org.agenda.todos", VIEW, 0);
    let listed = client.view_text(VIEW);
    assert!(listed.contains("TODO Unsaved"), "{listed}");
    // An ID taken out in the editor is gone, though the file on disk,
    // reached through the link, still has it.
    std::fs::write(root.join("ids.org"), "* Kept\n:PROPERTIES:\n:ID: gone\n:END:\n").unwrap();
    client.open(&format!("file://{}/ids.org", root.display()), "* Kept\n");
    let linking = format!("file://{}/linking.org", root.display());
    client.open(&linking, "[[id:gone][x]]\n");
    client.settle();
    let said = client
        .notifications
        .iter()
        .rev()
        .find(|notification| {
            notification.method == "textDocument/publishDiagnostics" && notification.params["uri"] == linking
        })
        .map(|notification| notification.params["diagnostics"].to_string())
        .unwrap_or_default();
    assert!(said.contains("Unknown ID"), "{said}");
    client.shutdown();
    std::fs::remove_file(root.join("ids.org")).unwrap();
    std::fs::remove_file(link).unwrap();
}

#[test]
fn reads_agenda_files_from_the_workspace() {
    let root = workspace("disk");
    let root_uri = format!("file://{}", root.display());
    let mut client = Client::editor(clock(), Some(&root_uri));
    client.command("org.agenda.todos", VIEW, 0);
    let listed = client.view_text(VIEW);
    expect![[r#"
        Global list of TODO items of type: ALL
          work:       TODO [#A] Write report                                    :office:
          home:       TODO Water plants
          work:       TODO Call the client
    "#]]
    .assert_eq(&listed);

    // "Water plants" repeats every week. Marking it done moves it to the
    // next week and leaves it open, as `org-todo` does. The file is not
    // open in the editor, so the edit carries no version.
    let requests = client.command("org.todo.next", VIEW, 2);
    let (uri, edits) = edits_of(&requests[0]);
    assert_eq!(uri, format!("{root_uri}/sub/home.org"));
    assert_eq!(requests[0].params["edit"]["documentChanges"][0]["textDocument"]["version"], Value::Null);
    let repeated = apply(HOME, &edits);
    expect![[r#"
        * TODO Water plants
        SCHEDULED: <2026-05-23 Sat +1w>
        :PROPERTIES:
        :LAST_REPEAT: [2026-05-18 Mon 10:30]
        :END:
        - State "DONE"       from "TODO"       [2026-05-18 Mon 10:30]
        * DONE Buy milk
    "#]]
    .assert_eq(&repeated);

    // The editor opens the file to apply the edit. What it holds now
    // counts, not what is on disk.
    client.open(&uri, &repeated);
    client.command("org.agenda.list", VIEW, 0);
    let agenda = client.view_text(VIEW);
    assert!(!agenda.contains("Sched. 2x"), "{agenda}");
    assert!(agenda.contains("Saturday   23 May 2026\n  home:       Scheduled:  TODO Water plants\n"), "{agenda}");
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
    client.command("org.agenda.todos", VIEW, 0);
    assert_eq!(client.view_text(VIEW), listed);

    // A change on disk shows after the next rebuild.
    std::fs::write(root.join("work.org"), "* TODO Only this\n").unwrap();
    client.command("org.agenda.redo", VIEW, 0);
    assert_eq!(
        client.view_text(VIEW),
        "Global list of TODO items of type: ALL\n  home:       TODO Water plants\n  work:       TODO Only this\n"
    );
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn agenda_files_option_selects_files() {
    let root = workspace("option");
    let options = json!({ "clock": { "today": "2026-05-18" }, "org_agenda_files": [format!("{}/sub", root.display())], "org_agenda_span": "day" });
    let mut client = Client::editor(options, None);
    client.command("org.agenda.list", VIEW, 0);
    assert_eq!(
        client.view_text(VIEW),
        "Day-agenda (W21):\nMonday     18 May 2026 W21\n  home:       Sched. 2x:  TODO Water plants\n"
    );
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn writes_a_file_for_clients_without_virtual_documents() {
    let capabilities = json!({ "window": { "showDocument": { "support": true } } });
    let mut client = Client::start(capabilities, clock(), None);
    client.open("file:///org/work.org", WORK);
    let requests = client.command("org.agenda.todos", "file:///org/work.org", 0);
    assert_eq!(methods(&requests), ["window/showDocument"]);
    let uri = requests[0].params["uri"].as_str().unwrap().to_string();
    assert!(uri.starts_with("file://") && uri.ends_with("/Agenda.org-agenda"), "{uri}");
    let path = PathBuf::from(uri.strip_prefix("file://").unwrap());
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.starts_with("Global list of TODO items"));

    // The editor opens that file; requests on it reach the agenda.
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri, "languageId": "org-agenda", "version": 1, "text": written } }),
    );
    let definition = client
        .request(
            "textDocument/definition",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 } }),
        )
        .unwrap();
    assert_eq!(definition["uri"], "file:///org/work.org");
    let tokens = client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": uri } })).unwrap();
    assert!(!tokens["data"].as_array().unwrap().is_empty());

    // A rebuild rewrites the file.
    client.command("org.agenda.list", &uri, 0);
    assert!(std::fs::read_to_string(&path).unwrap().starts_with("Week-agenda (W21):"));
    client.shutdown();
    assert!(!path.exists(), "the file is removed when the server stops");
}

#[test]
fn needs_a_client_that_can_show_documents() {
    let mut client = Client::start(json!({}), clock(), None);
    let error = client.request("workspace/executeCommand", json!({ "command": "org.agenda.list" })).unwrap_err();
    assert_eq!(error, "This editor cannot open documents on the server's request");
    let error = client.request("workspace/executeCommand", json!({ "command": "org.unknown" })).unwrap_err();
    assert_eq!(error, "org-lsp has no command `org.unknown`");
    client.shutdown();
}

/// The agenda lines from `from` up to the next line that starts with `until`.
fn lines_between(text: &str, from: &str, until: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in text.lines() {
        if line.starts_with(until) && inside {
            break;
        }
        inside |= line.starts_with(from);
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[test]
fn changes_priority_from_the_agenda_on_its_line() {
    let mut client = Client::editor(clock(), None);
    let mut work = WORK.to_string();
    client.open("file:///org/work.org", WORK);
    client.open("file:///org/home.org", HOME);
    client.command("org.agenda.list", VIEW, 0);
    let text = client.show_view();
    let line_of = |text: &str, needle: &str| text.lines().position(|line| line.contains(needle)).unwrap() as u32;
    // "Call the client" is due in two days and stands below today's
    // scheduled entry.
    let call = line_of(&text, "In   2 d.:");
    assert_eq!(text.lines().nth(call as usize - 1).unwrap(), "  home:       Sched. 2x:  TODO Water plants");

    // Up from no priority: the default, B. Nothing moves in the agenda.
    let requests = client.edit("org.priority.up", VIEW, (call, 14), json!({}), &mut work);
    assert_eq!(methods(&requests), ["workspace/applyEdit", "workspace/textDocumentContent/refresh"]);
    let (uri, edits) = edits_of(&requests[0]);
    assert_eq!(uri, "file:///org/work.org");
    assert_eq!(
        edits,
        [
            json!({ "range": { "start": { "line": 3, "character": 7 }, "end": { "line": 3, "character": 7 } }, "newText": "[#B] " })
        ]
    );
    client.received.clear();
    let text = client.refetch_view();
    client.settle();
    assert_eq!(methods(&client.received), [] as [&str; 0]);
    assert_eq!(text.lines().nth(call as usize).unwrap(), "  work:       In   2 d.:  TODO [#B] Call the client");

    // Up again: A, which would sort the entry above the other one. As in
    // Emacs, its line stays where it is until the agenda is built again
    // (`org-agenda-change-all-lines`), and so does the cursor.
    let requests = client.edit("org.priority.up", VIEW, (call, 14), json!({}), &mut work);
    assert_eq!(methods(&requests), ["workspace/applyEdit", "workspace/textDocumentContent/refresh"]);
    client.received.clear();
    let text = client.refetch_view();
    client.settle();
    assert_eq!(methods(&client.received), [] as [&str; 0]);
    assert_eq!(
        lines_between(&text, "  home:       Sched", "Tuesday"),
        "  home:       Sched. 2x:  TODO Water plants\n  work:       In   2 d.:  TODO [#A] Call the client\n"
    );
    // Built again, it sorts above.
    client.command("org.agenda.redo", VIEW, 0);
    let text = client.refetch_view();
    assert_eq!(
        lines_between(&text, "  work:       In", "Tuesday"),
        "  work:       In   2 d.:  TODO [#A] Call the client\n  home:       Sched. 2x:  TODO Water plants\n"
    );
    let call = call - 1;

    // Past the highest priority comes none, and from there the same key
    // goes on at the lowest.
    client.edit("org.priority.up", VIEW, (call, 0), json!({}), &mut work);
    assert_eq!(work.lines().nth(3).unwrap(), "* TODO Call [[https://example.com][the client]]");
    let text = client.refetch_view();
    let call = line_of(&text, "In   2 d.:");
    client.edit("org.priority.up", VIEW, (call, 0), json!({}), &mut work);
    assert_eq!(work.lines().nth(3).unwrap(), "* TODO [#C] Call [[https://example.com][the client]]");
    // The other direction, from the file this time.
    client.edit("org.priority.down", "file:///org/work.org", (4, 3), json!({}), &mut work);
    assert_eq!(work.lines().nth(3).unwrap(), "* TODO Call [[https://example.com][the client]]");
    // Something else happened in between: the cycle starts over.
    work.push_str("Some text.\n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": "file:///org/work.org", "version": 50 }, "contentChanges": [{ "text": work }] }),
    );
    client.edit("org.priority.down", "file:///org/work.org", (4, 3), json!({}), &mut work);
    assert_eq!(work.lines().nth(3).unwrap(), "* TODO [#B] Call [[https://example.com][the client]]");
    client.shutdown();
}

/// Hours and minutes (`org-agenda-date-later-hours`, `-minutes`): a plain
/// `S-<right>` right after one of them goes on by the same unit, as
/// Emacs's `last-command` has it; after anything else, by days.
#[test]
fn moves_times_by_hours_and_minutes() {
    const DAY: &str = "* TODO Write\nSCHEDULED: <2026-05-18 Mon 09:00>\n";
    let mut client = Client::editor(clock(), None);
    let mut file = DAY.to_string();
    client.open("file:///org/day.org", DAY);
    client.command("org.agenda.list", VIEW, 0);
    client.show_view();
    // The entry's line moves as its time does, past the current time.
    let run = |client: &mut Client, command: &str, file: &mut String| {
        let text = client.refetch_view();
        let line = text.lines().position(|line| line.contains("TODO Write")).unwrap() as u32;
        client.edit(command, VIEW, (line, 0), json!({}), file);
        file.lines().nth(1).unwrap().to_string()
    };
    assert_eq!(run(&mut client, "org.date.later.hours", &mut file), "SCHEDULED: <2026-05-18 Mon 10:00>");
    assert_eq!(run(&mut client, "org.date.later", &mut file), "SCHEDULED: <2026-05-18 Mon 11:00>");
    assert_eq!(run(&mut client, "org.date.earlier.minutes", &mut file), "SCHEDULED: <2026-05-18 Mon 10:55>");
    assert_eq!(run(&mut client, "org.date.earlier", &mut file), "SCHEDULED: <2026-05-18 Mon 10:50>");
    client.command("org.agenda.redo", VIEW, 0);
    assert_eq!(run(&mut client, "org.date.later", &mut file), "SCHEDULED: <2026-05-19 Tue 10:50>");
    // In a file there is no such command.
    let error = client
        .request(
            "workspace/executeCommand",
            json!({ "command": "org.date.later.hours", "arguments": [{ "textDocument": { "uri": "file:///org/day.org" }, "position": { "line": 1, "character": 0 } }] }),
        )
        .unwrap_err();
    assert!(error.contains("agenda"), "{error}");
    client.shutdown();
}

#[test]
fn changes_dates_from_the_agenda() {
    const TRIP: &str =
        "* Trip <2026-05-21 Thu>--<2026-05-22 Fri>\n* TODO Water plants\nSCHEDULED: <2026-05-16 Sat +1w>\n";
    let mut client = Client::editor(clock(), None);
    let mut home = TRIP.to_string();
    client.open("file:///org/home.org", TRIP);
    client.command("org.agenda.list", VIEW, 0);
    let text = client.show_view();
    let line_of = |text: &str, needle: &str| text.lines().position(|line| line.contains(needle)).unwrap() as u32;

    // A date that has passed goes to today with the first step.
    let plants = line_of(&text, "Sched. 2x:");
    let requests = client.edit("org.date.later", VIEW, (plants, 0), json!({}), &mut home);
    assert_eq!(home.lines().nth(2).unwrap(), "SCHEDULED: <2026-05-18 Mon +1w>");
    let (_, edits) = edits_of(&requests[0]);
    // Only what differs is replaced.
    assert_eq!(
        edits,
        [
            json!({ "range": { "start": { "line": 2, "character": 21 }, "end": { "line": 2, "character": 26 } }, "newText": "8 Mon" })
        ]
    );
    // The line stays where it is, the new date at its end, as Emacs shows
    // it until the agenda is built again (`org-agenda-show-new-time`).
    let text = client.refetch_view();
    let shown = |date: &str| format!("  home:       Sched. 2x:  TODO Water plants           => <{date} +1w> ");
    assert_eq!(text.lines().nth(plants as usize).unwrap(), shown("2026-05-18 Mon"));

    // From there, day by day: the line and the cursor stay.
    client.received.clear();
    client.edit("org.date.later", VIEW, (plants, 0), json!({}), &mut home);
    assert_eq!(home.lines().nth(2).unwrap(), "SCHEDULED: <2026-05-19 Tue +1w>");
    client.received.clear();
    let text = client.refetch_view();
    client.settle();
    assert_eq!(methods(&client.received), [] as [&str; 0]);
    assert_eq!(text.lines().nth(plants as usize).unwrap(), shown("2026-05-19 Tue"));

    // A count is a number of days.
    client.edit("org.date.earlier", VIEW, (plants, 0), json!({ "count": 3 }), &mut home);
    assert_eq!(home.lines().nth(2).unwrap(), "SCHEDULED: <2026-05-16 Sat +1w>");

    // A date range moves as a whole, from either of its days.
    let text = client.refetch_view();
    let trip = line_of(&text, "(2/2):  Trip");
    client.edit("org.date.later", VIEW, (trip, 0), json!({}), &mut home);
    assert_eq!(home.lines().next().unwrap(), "* Trip <2026-05-22 Fri>--<2026-05-23 Sat>");

    // The TODO list has entries, but no dates.
    client.command("org.agenda.todos", VIEW, 0);
    client.refetch_view();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } });
    let error = client
        .request("workspace/executeCommand", json!({ "command": "org.date.later", "arguments": [context] }))
        .unwrap_err();
    assert_eq!(error, "The TODO list shows no dates to change");
    // Its lines offer no date actions either.
    let actions = client
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": VIEW },
                "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 0 } },
                "context": { "diagnostics": [] }
            }),
        )
        .unwrap();
    let kinds: Vec<&str> = actions.as_array().unwrap().iter().map(|action| action["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "org.todo.next",
            "org.todo.previous",
            "org.priority.up",
            "org.priority.down",
            "org.clock.in",
            "org.archive.subtree",
            "org.agenda.goto",
            "org.agenda.goto.other"
        ]
    );
    client.shutdown();
}

#[test]
fn changes_timestamps_and_priorities_in_a_file() {
    const NOTES: &str = "* TODO Call them :work:\nSCHEDULED: <2026-05-18 Mon 10:58-11:30 +1w>\nSome text.\n";
    const URI: &str = "file:///org/notes.org";
    let mut client = Client::editor(clock(), None);
    let mut notes = NOTES.to_string();
    client.open(URI, NOTES);
    let line = |text: &str, number: usize| text.lines().nth(number).unwrap().to_string();

    // The part under the cursor changes: the day, …
    client.edit("org.timestamp.up", URI, (1, 21), json!({}), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: <2026-05-19 Tue 10:58-11:30 +1w>");
    // … the minutes, in steps of five and with the end of the range, …
    client.edit("org.timestamp.up", URI, (1, 30), json!({}), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: <2026-05-19 Tue 11:00-11:35 +1w>");
    // … by exactly the count that was given, …
    client.edit("org.timestamp.down", URI, (1, 30), json!({ "count": 2 }), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: <2026-05-19 Tue 10:58-11:33 +1w>");
    // … and the repeater.
    client.edit("org.timestamp.up", URI, (1, 40), json!({}), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: <2026-05-19 Tue 10:58-11:33 +2w>");
    // On a bracket the timestamp becomes inactive.
    client.edit("org.timestamp.up", URI, (1, 11), json!({}), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: [2026-05-19 Tue 10:58-11:33 +2w]");
    // A day later, wherever in the timestamp the cursor is.
    client.edit("org.date.later", URI, (1, 14), json!({ "count": 7 }), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: [2026-05-26 Tue 10:58-11:33 +2w]");

    // The shifted cursor keys act on what the cursor is on.
    client.edit("org.shift.down", URI, (1, 21), json!({}), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: [2026-05-25 Mon 10:58-11:33 +2w]");
    client.edit("org.shift.left", URI, (1, 30), json!({}), &mut notes);
    assert_eq!(line(&notes, 1), "SCHEDULED: [2026-05-24 Sun 10:58-11:33 +2w]");
    client.edit("org.shift.up", URI, (0, 3), json!({}), &mut notes);
    assert_eq!(line(&notes, 0), format!("* TODO [#B] Call them{}:work:", " ".repeat(50)));
    client.edit("org.shift.right", URI, (0, 3), json!({}), &mut notes);
    assert_eq!(line(&notes, 0), format!("* DONE [#B] Call them{}:work:", " ".repeat(50)));
    // The priority commands work from anywhere in the entry.
    client.edit("org.priority.up", URI, (2, 4), json!({}), &mut notes);
    assert_eq!(line(&notes, 0), format!("* DONE [#A] Call them{}:work:", " ".repeat(50)));

    // Where a command means nothing, the server says so in a way that an
    // editor can tell from a failure: the key may then do something else.
    let run = |client: &mut Client, command: &str, uri: &str, position: (u32, u32)| {
        let context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": position.0, "character": position.1 } });
        client.request_raw("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
    };
    for (command, position) in [("org.timestamp.up", (2, 4)), ("org.shift.up", (2, 4)), ("org.date.later", (0, 3))] {
        let error = run(&mut client, command, URI, position).unwrap_err();
        assert_eq!(error.data, Some(json!({ "notApplicable": true })), "{command}: {}", error.message);
    }
    let error = run(&mut client, "org.timestamp.up", URI, (2, 4)).unwrap_err();
    assert_eq!(error.message, "Not at a timestamp");
    // A command that applies but cannot be done is a plain failure.
    client.open("file:///org/empty.org", "* a\n");
    client.command("org.agenda.todos", VIEW, 0);
    let error = run(&mut client, "org.timestamp.up", VIEW, (0, 0)).unwrap_err();
    assert_eq!((error.message.as_str(), error.data), ("Command not allowed in this line", None));

    // The actions at a timestamp.
    let actions = client
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": URI },
                "range": { "start": { "line": 1, "character": 21 }, "end": { "line": 1, "character": 21 } },
                "context": { "diagnostics": [], "only": ["org.timestamp", "org.date"] }
            }),
        )
        .unwrap();
    let titles: Vec<&str> =
        actions.as_array().unwrap().iter().map(|action| action["title"].as_str().unwrap()).collect();
    assert_eq!(
        titles,
        [
            "Increase the part of the timestamp at the cursor",
            "Decrease the part of the timestamp at the cursor",
            "Move the date one day later",
            "Move the date one day earlier"
        ]
    );
    client.shutdown();
}

/// Conformance against Emacs: `tests/agenda-actions/cases.json` holds agenda
/// files, a line of the agenda, a command and what the files read after
/// Emacs ran its own agenda command there (see
/// `scripts/agenda_action_reference.py`).
#[test]
fn agenda_actions_match_emacs() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/agenda-actions/cases.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    // Each case has a server of its own: several at a time, each core
    // taking the next case when it is done with one.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut results: Vec<(usize, String, bool)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(case) = cases.get(index) else { break done };
                        let (failures, changed) = agenda_action_case(index, case);
                        done.push((index, failures, changed));
                    }
                })
            })
            .collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    results.sort_by_key(|(index, ..)| *index);
    let failures: String = results.iter().map(|(_, failures, _)| failures.as_str()).collect();
    let changed = results.iter().filter(|(.., changed)| *changed).count();
    assert!(failures.is_empty(), "agenda commands differ from Emacs:{failures}");
    // The comparison means something only if most commands changed a file.
    assert!(changed > cases.len() / 2, "{changed} of {} cases changed a file", cases.len());
}

/// One case of `agenda_actions_match_emacs`: how it differs from Emacs,
/// and whether the command changed a file.
fn agenda_action_case(index: usize, case: &Value) -> (String, bool) {
    let mut failures = String::new();
    let (today, now) = case["clock"].as_str().unwrap().split_once(' ').unwrap();
    let mut options = case.get("options").cloned().unwrap_or_else(|| json!({}));
    options["clock"] = json!({ "today": today, "now": now });
    options["org_agenda_span"] = case.get("span").cloned().unwrap_or_else(|| json!("week"));
    let mut client = Client::editor(options, None);
    // The files in a directory of the case's own: archiving writes the
    // archive file beside them.
    let dir = std::env::temp_dir().join(format!("org-lsp-agenda-action-{}-{index}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let uri = |name: &str| format!("file://{}/{name}", dir.display());
    let files = case["files"].as_object().unwrap();
    for (name, text) in files {
        client.open(&uri(name), text.as_str().unwrap());
    }
    let todo_list = case.get("view").and_then(Value::as_str) == Some("todo");
    client.command(if todo_list { "org.agenda.todos" } else { "org.agenda.list" }, VIEW, 0);
    let view = client.view_text(VIEW);
    let needle = case["line"].as_str().unwrap();
    let line = view.lines().position(|line| line.contains(needle)).unwrap_or_else(|| panic!("no `{needle}`"));
    let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    if let Some(count) = case.get("count").filter(|count| !count.is_null()) {
        context["count"] = count.clone();
    }
    let command = format!("org.{}", case["command"].as_str().unwrap().replace('-', "."));
    // A bulk action: `m` on the lines of its marks, then `B` with the
    // action's key and the answer to what it asks.
    let bulk = case["command"] == "bulk";
    if bulk {
        for mark in case["marks"].as_array().unwrap() {
            let text = client.view_text(VIEW);
            let at = text.lines().position(|line| line.contains(mark.as_str().unwrap())).unwrap();
            let at = json!({ "textDocument": { "uri": VIEW }, "position": { "line": at, "character": 0 } });
            client
                .request("workspace/executeCommand", json!({ "command": "org.agenda.bulk.mark", "arguments": [at] }))
                .unwrap();
            client.settle();
        }
        let text = client.view_text(VIEW);
        let line = text.lines().position(|line| line.contains(needle)).unwrap();
        context["position"]["line"] = json!(line);
    }
    // A command that asks for a date first says what the prompt
    // starts with, and then runs with the answer.
    if bulk {
    } else if let Some(answer) = case.get("answer") {
        let asked = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        if let (Ok(asked), Value::Object(_)) = (&asked, &case["expected"]) {
            if asked["input"]["value"] != case["prompt"] {
                failures.push_str(&format!(
                    "\ncase {index}: {command} on `{needle}` offers {} where Emacs offers {}\n",
                    asked["input"]["value"], case["prompt"]
                ));
            }
        }
        context["input"] = answer.clone();
    }
    client.received.clear();
    let result = if bulk {
        let action = "org.agenda.bulk.action";
        let run = |client: &mut Client, context: &Value| {
            let result =
                client.request("workspace/executeCommand", json!({ "command": action, "arguments": [context] }));
            client.settle();
            result
        };
        let mut result = run(&mut client, &context);
        for (step, input) in
            [(json!("action"), case["action"].clone()), (case["action"].clone(), case["answer"].clone())]
        {
            match &result {
                Ok(value) if value.get("input").is_some() => {
                    context["step"] = step;
                    context["input"] = input;
                    context["answers"] = json!("");
                    result = run(&mut client, &context);
                }
                _ => break,
            }
        }
        result
    } else {
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    // The files as they read once the editor has applied the edit.
    let mut after: serde_json::Map<String, Value> = files.clone();
    // An archive file left unsaved, as Emacs leaves it, is no file of
    // the case.
    for request in client.received.iter().filter(|request| request.method == "workspace/applyEdit") {
        for change in request.params["edit"]["documentChanges"].as_array().unwrap() {
            let uri = change["textDocument"]["uri"].as_str().unwrap();
            let name = uri.rsplit('/').next().unwrap().to_string();
            let Some(now) = after.get(&name).and_then(Value::as_str) else { continue };
            let changed = apply(now, change["edits"].as_array().unwrap());
            after.insert(name, Value::String(changed));
        }
    }
    let changed = after != *files;
    // A command that changes the view: the new text, and where the
    // cursor goes in it.
    if let (Some(agenda), Ok(_)) = (case.get("agenda"), &result) {
        // The editor applies the edits, as the server then learns.
        for (name, text) in &after {
            if files.get(name) != Some(text) {
                client.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": { "uri": uri(name), "version": 100 },
                        "contentChanges": [{ "text": text }],
                    }),
                );
            }
        }
        client.settle();
        let shown = client.view_text(VIEW);
        let reveal = client.received.iter().rev().find(|request| request.method == "window/showDocument");
        // Without being moved, the cursor stays on the line it was on.
        let cursor = reveal
            .map(|request| request.params["selection"]["start"]["line"].clone())
            .or_else(|| Some(context["position"]["line"].clone()));
        if shown != agenda.as_str().unwrap() || cursor.as_ref() != Some(&case["cursor"]) {
            failures.push_str(&format!(
                "\ncase {index}: {command} `{}`\n--- emacs (cursor {})\n{}\n--- org-lsp (cursor {cursor:?})\n{shown}\n",
                case["answer"],
                case["cursor"],
                agenda.as_str().unwrap()
            ));
        }
    }
    let same = match (&case["expected"], &result) {
        // Where Emacs refuses, so must the server.
        (Value::String(_), Err(_)) => true,
        (Value::Object(expected), Ok(_)) => *expected == after,
        _ => false,
    };
    if !same {
        failures.push_str(&format!(
            "\ncase {index}: {command} on `{needle}` (count {})\n--- emacs\n{:#}\n--- org-lsp ({result:?})\n{:#}\n",
            case["count"],
            case["expected"],
            Value::Object(after)
        ));
    }
    client.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    (failures, changed)
}

/// Keys can come faster than the agenda is redrawn. A line number then
/// names a line of the text the editor still shows. The command must reach
/// the entry the user sees there, never the one that has since taken its
/// place.
#[test]
fn a_command_from_a_stale_agenda_reaches_its_entry() {
    const NOTES: &str = "* TODO First\nSCHEDULED: <2026-05-18 Mon>\n* TODO Second\nSCHEDULED: <2026-05-18 Mon>\n";
    const URI: &str = "file:///org/notes.org";
    let mut client = Client::editor(clock(), None);
    let mut notes = NOTES.to_string();
    client.open(URI, NOTES);
    client.command("org.agenda.list", VIEW, 0);
    let text = client.show_view();
    let line_of = |text: &str, needle: &str| text.lines().position(|line| line.contains(needle)).unwrap() as u32;
    let first = line_of(&text, "TODO First");
    assert_eq!(line_of(&text, "TODO Second"), first + 1);

    // "First" moves to Tuesday. As in Emacs, its line stays until the
    // agenda is redone, with the new date at its end; the same key again
    // moves it once more.
    client.edit("org.date.later", VIEW, (first, 0), json!({}), &mut notes);
    assert_eq!(notes, "* TODO First\nSCHEDULED: <2026-05-19 Tue>\n* TODO Second\nSCHEDULED: <2026-05-18 Mon>\n");
    let shown = client.view_text(VIEW);
    assert!(shown.lines().nth(first as usize).unwrap().ends_with(" => <2026-05-19 Tue> "), "{shown}");
    client.edit("org.date.later", VIEW, (first, 0), json!({}), &mut notes);
    assert_eq!(notes, "* TODO First\nSCHEDULED: <2026-05-20 Wed>\n* TODO Second\nSCHEDULED: <2026-05-18 Mon>\n");
    client.refetch_view();
    client.settle();

    // A change typed in the file and saved redoes the agenda: "Second" now
    // has the line of "First". The editor has not fetched the new text yet.
    notes = notes.replace("* TODO Second", "* TODO Second :x:");
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": client.file_version }, "contentChanges": [{ "text": notes }] }),
    );
    client.notify("textDocument/didSave", json!({ "textDocument": { "uri": URI } }));
    client.settle();
    let text = client.view_text(VIEW);
    assert!(text.lines().nth(first as usize).unwrap().contains("TODO Second"), "{text}");
    client.edit("org.date.later", VIEW, (first, 0), json!({}), &mut notes);
    assert!(notes.starts_with("* TODO First\nSCHEDULED: <2026-05-21 Thu>\n"), "{notes}");
    // What the editor asks about its old text is answered from that text.
    let definition = client
        .request(
            "textDocument/definition",
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": first, "character": 0 } }),
        )
        .unwrap();
    assert_eq!(definition["range"]["start"]["line"], 0);

    // Once the editor shows the new text, a line means what it shows.
    client.refetch_view();
    client.settle();
    client.edit("org.date.later", VIEW, (first, 0), json!({}), &mut notes);
    assert!(notes.ends_with("* TODO Second :x:\nSCHEDULED: <2026-05-19 Tue>\n"), "{notes}");
    client.shutdown();
}

/// Two repeating entries one after the other. Done, the first is logged
/// (`org-log-repeat`), which pushes the second down its file while the
/// agenda keeps its lines: commands on the second's line still reach it.
#[test]
fn held_lines_follow_entries_pushed_down_their_file() {
    const NOTES: &str =
        "* TODO First\nSCHEDULED: <2026-05-18 Mon +1d>\n* TODO Second\nSCHEDULED: <2026-05-18 Mon +1d>\n";
    const URI: &str = "file:///org/notes.org";
    let mut client = Client::editor(clock(), None);
    let mut notes = NOTES.to_string();
    client.open(URI, NOTES);
    client.command("org.agenda.list", VIEW, 0);
    let text = client.show_view();
    let line_of = |text: &str, needle: &str| text.lines().position(|line| line.contains(needle)).unwrap() as u32;
    let first = line_of(&text, "TODO First");
    let second = first + 1;
    assert!(text.lines().nth(second as usize).unwrap().contains("TODO Second"));

    client.edit("org.todo.next", VIEW, (first, 0), json!({}), &mut notes);
    assert!(notes.starts_with("* TODO First\nSCHEDULED: <2026-05-19 Tue +1d>\n"), "{notes}");
    let pushed = notes.lines().position(|line| line == "* TODO Second").unwrap();
    assert!(pushed > 2, "{notes}");
    let shown = client.refetch_view();
    client.settle();
    assert_eq!(shown.lines().nth(first as usize).unwrap(), "  notes:      Scheduled:  DONE First");
    assert_eq!(shown.lines().nth(second as usize).unwrap(), "  notes:      Scheduled:  TODO Second");

    // Going to the second entry finds it where it is now.
    let requests = client.command("org.agenda.goto", VIEW, second);
    let reveal = requests.iter().find(|request| request.method == "window/showDocument").expect("a reveal");
    assert_eq!(reveal.params["selection"]["start"]["line"], pushed as u64);
    // Its state and its date change, and nothing else does.
    client.edit("org.todo.next", VIEW, (second, 0), json!({}), &mut notes);
    assert_eq!(notes.matches("SCHEDULED: <2026-05-19 Tue +1d>").count(), 2, "{notes}");
    assert_eq!(notes.matches("LAST_REPEAT").count(), 2, "{notes}");
    client.edit("org.date.later", VIEW, (second, 0), json!({}), &mut notes);
    assert_eq!(notes.matches("SCHEDULED: <2026-05-19 Tue +1d>").count(), 1, "{notes}");
    assert_eq!(notes.matches("SCHEDULED: <2026-05-20 Wed +1d>").count(), 1, "{notes}");
    let second_at = notes.find("* TODO Second").unwrap();
    assert!(notes[second_at..].contains("<2026-05-20 Wed +1d>"), "{notes}");
    let shown = client.refetch_view();
    client.settle();
    assert_eq!(shown.lines().nth(first as usize).unwrap(), "  notes:      Scheduled:  DONE First");
    let line = shown.lines().nth(second as usize).unwrap();
    assert!(
        line.starts_with("  notes:      Scheduled:  DONE Second") && line.ends_with(" => <2026-05-20 Wed +1d> "),
        "{shown}"
    );

    // A priority after the date: the line is written anew, the new date
    // no longer at its end (`org-agenda-change-all-lines`).
    client.edit("org.priority.up", VIEW, (second, 0), json!({}), &mut notes);
    assert!(notes.contains("* TODO [#B] Second"), "{notes}");
    let shown = client.refetch_view();
    client.settle();
    assert_eq!(shown.lines().nth(second as usize).unwrap(), "  notes:      Scheduled:  TODO [#B] Second");
    client.shutdown();
}

#[test]
fn asks_for_a_date_and_uses_the_answer() {
    const NOTES: &str = "* TODO Call them\nSCHEDULED: <2026-05-20 Wed 10:00 +1w>\n* Notes\nSee \n";
    const URI: &str = "file:///org/notes.org";
    let mut client = Client::editor(clock(), None);
    let mut notes = NOTES.to_string();
    client.open(URI, NOTES);
    let at = |line: u32, character: u32, extra: Value| {
        let mut context =
            json!({ "textDocument": { "uri": URI }, "position": { "line": line, "character": character } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        context
    };

    // Without an answer the command says what to ask, starting from the
    // time of the date the entry has.
    let asked = client
        .request("workspace/executeCommand", json!({ "command": "org.schedule", "arguments": [at(0, 0, json!({}))] }))
        .unwrap();
    assert_eq!(asked, json!({ "input": { "kind": "date", "prompt": "Schedule", "value": "10:00" } }));
    // What an answer means, while it is typed.
    let preview = |client: &mut Client, input: &str| {
        let context = at(0, 0, json!({ "command": "org.schedule", "input": input }));
        client.request("workspace/executeCommand", json!({ "command": "org.date.preview", "arguments": [context] }))
    };
    assert_eq!(preview(&mut client, "fri 9:00").unwrap(), json!({ "timestamp": "<2026-05-22 Fri 09:00>" }));
    assert_eq!(preview(&mut client, "++1").unwrap(), json!({ "timestamp": "<2026-05-21 Thu>" }));

    // With one it runs; the repeater stays.
    client.edit("org.schedule", URI, (0, 0), json!({ "input": "fri" }), &mut notes);
    assert_eq!(notes.lines().nth(1).unwrap(), "SCHEDULED: <2026-05-22 Fri +1w>");
    client.edit("org.deadline", URI, (0, 0), json!({ "input": "+1w" }), &mut notes);
    // As in Emacs, a new keyword starts the planning line.
    assert_eq!(notes.lines().nth(1).unwrap(), "DEADLINE: <2026-05-25 Mon> SCHEDULED: <2026-05-22 Fri +1w>");

    // A timestamp goes in at the cursor, which then stands after it.
    let requests = client.edit("org.timestamp.insert.inactive", URI, (3, 4), json!({ "input": "3pm" }), &mut notes);
    assert_eq!(notes.lines().nth(3).unwrap(), "See [2026-05-18 Mon 15:00]");
    assert_eq!(methods(&requests), ["workspace/applyEdit", "window/showDocument"]);
    assert_eq!(requests[1].params["uri"], URI);
    assert_eq!(requests[1].params["selection"]["start"], json!({ "line": 3, "character": 26 }));
    // Right after it, the same command adds the end of a range.
    client.edit("org.timestamp.insert.inactive", URI, (3, 26), json!({ "input": "tue" }), &mut notes);
    assert_eq!(notes.lines().nth(3).unwrap(), "See [2026-05-18 Mon 15:00]--[2026-05-19 Tue]");

    // Nothing to schedule before the first headline, and nothing from the
    // agenda yet.
    client.open("file:///org/intro.org", "Intro\n* a\n");
    let context =
        json!({ "textDocument": { "uri": "file:///org/intro.org" }, "position": { "line": 0, "character": 0 } });
    let error = client
        .request_raw("workspace/executeCommand", json!({ "command": "org.schedule", "arguments": [context] }))
        .unwrap_err();
    assert_eq!(error.data, Some(json!({ "notApplicable": true })));
    client.shutdown();
}

#[test]
fn shows_a_calendar_with_the_date_prompt() {
    const NOTES: &str = "* TODO Call them\nSCHEDULED: <2026-05-20 Wed 10:00 +1w>\n* Notes\n";
    const URI: &str = "file:///org/notes.org";
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let mut client = Client::with_date_prompt(clock());
    let mut notes = NOTES.to_string();
    client.open(URI, NOTES);
    let manifest = &client.initialize["capabilities"]["experimental"]["org"];
    assert_eq!(manifest["datePrompt"]["uri"], PROMPT);
    let at = |line: u32, character: u32| json!({ "textDocument": { "uri": URI }, "position": { "line": line, "character": character } });
    let on_prompt = |line: u32, character: u32| json!({ "textDocument": { "uri": PROMPT }, "position": { "line": line, "character": character } });
    let run = |client: &mut Client, command: &str, context: Value| {
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };

    // The calendar opens on the old date with the cursor on its day; the
    // answer is asked for only from there.
    let asked = run(&mut client, "org.schedule", at(0, 0)).unwrap();
    assert_eq!(asked, Value::Null);
    assert_eq!(methods(&client.received), ["window/showDocument"]);
    assert_eq!(client.received[0].params["uri"], PROMPT);
    let text = client.view_text(PROMPT);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "          April 2026                May 2026                June 2026");
    assert_eq!(lines[lines.len() - 1], "SCHEDULED Date+time [2026-05-20]: 10:00    => <2026-05-20 Wed 10:00>");
    let cursor = &client.received[0].params["selection"]["start"];
    let (line, character) = (cursor["line"].as_u64().unwrap() as usize, cursor["character"].as_u64().unwrap() as usize);
    assert_eq!(&lines[line][character - 1..=character], "20");
    client.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": PROMPT, "languageId": "org-date", "version": 1, "text": text } }),
    );
    client.settle();

    // A day later, from the cursor: new text, then the cursor on Thursday.
    run(&mut client, "org.calendar.day.later", on_prompt(line as u32, character as u32)).unwrap();
    assert_eq!(methods(&client.received), ["workspace/textDocumentContent/refresh"]);
    let text = client.view_text(PROMPT);
    assert!(text.ends_with("10:00    => <2026-05-21 Thu 10:00>\n"), "{text}");
    client.received.clear();
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": PROMPT, "version": 2 }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    assert_eq!(methods(&client.received), ["window/showDocument"]);
    assert_eq!(client.received[0].params["selection"]["start"]["character"], character as u64 + 3);
    // Tokens mark the selected day.
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": PROMPT } })).unwrap();
    assert!(!tokens["data"].as_array().unwrap().is_empty());

    // Typing: the minibuffer starts from what was typed, and its answer
    // ends with the day that was moved to.
    let asked = run(&mut client, "org.calendar.type", on_prompt(0, 0)).unwrap();
    assert_eq!(asked["input"]["prompt"], "SCHEDULED Date+time [2026-05-20]");
    assert_eq!(asked["input"]["value"], "10:00");
    let mut typed = on_prompt(0, 0);
    typed["input"] = json!("15:00");
    let done = run(&mut client, "org.calendar.type", typed).unwrap();
    // Emacs says what it did, with the repeater the entry keeps.
    assert_eq!(done, json!({ "close": PROMPT, "message": "Scheduled to <2026-05-21 Thu 15:00 +1w>" }));
    let (_, edits) = edits_of(&client.received[0]);
    notes = apply(&notes, &edits);
    assert_eq!(notes.lines().nth(1).unwrap(), "SCHEDULED: <2026-05-21 Thu 15:00 +1w>");
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": client.file_version }, "contentChanges": [{ "text": notes }] }),
    );

    // A day picked with RET; months and years move; cancelling closes.
    run(&mut client, "org.deadline", at(0, 0)).unwrap();
    run(&mut client, "org.calendar.month.later", on_prompt(0, 0)).unwrap();
    assert!(client.view_text(PROMPT).contains("=> <2026-06-18 Thu>"));
    run(&mut client, "org.calendar.year.earlier", on_prompt(0, 0)).unwrap();
    assert!(client.view_text(PROMPT).contains("=> <2025-06-18 Wed>"));
    run(&mut client, "org.calendar.today", on_prompt(0, 0)).unwrap();
    let done = run(&mut client, "org.calendar.select", on_prompt(0, 0)).unwrap();
    assert_eq!(done, json!({ "close": PROMPT, "message": "Deadline on <2026-05-18 Mon>" }));
    let (_, edits) = edits_of(&client.received[0]);
    notes = apply(&notes, &edits);
    assert_eq!(notes.lines().nth(1).unwrap(), "DEADLINE: <2026-05-18 Mon> SCHEDULED: <2026-05-21 Thu 15:00 +1w>");
    run(&mut client, "org.timestamp.insert", at(2, 0)).unwrap();
    assert_eq!(run(&mut client, "org.calendar.cancel", on_prompt(0, 0)).unwrap(), json!({ "close": PROMPT }));
    assert_eq!(run(&mut client, "org.calendar.today", on_prompt(0, 0)).unwrap_err(), "No date prompt is open");
    client.shutdown();
}

#[test]
fn names_the_files_to_save() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/b.org", "* b\n");
    client.open("file:///org/a.org", "* a\n");
    let result =
        client.request("workspace/executeCommand", json!({ "command": "org.agenda.save", "arguments": [] })).unwrap();
    assert_eq!(
        result,
        json!({ "save": ["file:///org/a.org", "file:///org/b.org"], "message": "Saving all Org buffers... done" })
    );
    client.shutdown();
}

#[test]
fn completes_keywords_and_tags_in_a_headline() {
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/c.org", "* TODO a :work:home:\n* D\n* b :w\n");
    let complete = |client: &mut Client, line: u32, character: u32| {
        let params = json!({ "textDocument": { "uri": "file:///org/c.org" }, "position": { "line": line, "character": character } });
        let items = client.request("textDocument/completion", params).unwrap();
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["label"].clone(), item["textEdit"]["range"]["start"]["character"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(complete(&mut client, 1, 3), [(json!("DONE"), json!(2))]);
    assert_eq!(complete(&mut client, 2, 6), [(json!("work"), json!(5))]);
    assert_eq!(
        client.initialize["capabilities"]["completionProvider"]["triggerCharacters"],
        json!([":", "+", "[", "/", "*", "#", "\\"])
    );
    client.shutdown();
}

/// File names in a link, from the directory of the file, and the
/// headlines of the file named.
#[test]
fn completes_file_names_in_links() {
    let root = workspace("complete-files");
    let uri = format!("file://{}/c.org", root.display());
    let mut client = Client::editor(clock(), None);
    client.open(&uri, "[[file:\n[[file:sub/\n[[file:work.org::*\n");
    let complete = |client: &mut Client, line: u32, character: u32| {
        let params = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } });
        let items = client.request("textDocument/completion", params).unwrap();
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["textEdit"]["newText"].as_str().unwrap().to_string(), item["kind"].as_u64().unwrap()))
            .collect::<Vec<_>>()
    };
    const FILE: u64 = 17;
    const FOLDER: u64 = 19;
    assert_eq!(
        complete(&mut client, 0, 7),
        [("notes.txt".to_string(), FILE), ("sub/".to_string(), FOLDER), ("work.org".to_string(), FILE)]
    );
    assert_eq!(complete(&mut client, 1, 11), [("home.org".to_string(), FILE)]);
    let headlines: Vec<String> = complete(&mut client, 2, 19).into_iter().map(|(text, _)| text).collect();
    assert_eq!(
        headlines,
        ["Write report", "Call [[https://example.com][the client]]", "Meeting <2026-05-19 Tue 14:00-15:00>"]
    );
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// With `completeTagsAlwaysOfferAllAgendaTags`, a tag is completed from
/// the agenda files too, after the file's own.
#[test]
fn completes_tags_of_the_agenda_files() {
    let root = workspace("tags");
    std::fs::write(root.join("sub/tagged.org"), "#+FILETAGS: :project:\n* a :errand:work:\n").unwrap();
    let mut options = clock();
    options["org_agenda_files"] = json!([root.join("sub").display().to_string()]);
    let file = format!("file://{}/c.org", root.display());
    let complete = |client: &mut Client| {
        client.open(&file, "* a :zoo:\n* b :\n");
        let params = json!({ "textDocument": { "uri": file }, "position": { "line": 1, "character": 5 } });
        let items = client.request("textDocument/completion", params).unwrap();
        let mut items = items.as_array().unwrap().clone();
        items.sort_by_key(|item| item["sortText"].as_str().unwrap_or("").to_string());
        items.iter().map(|item| item["label"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let mut client = Client::editor(options.clone(), None);
    assert_eq!(complete(&mut client), ["zoo"], "the file's own, as Org does by default");
    client.shutdown();
    options["org_complete_tags_always_offer_all_agenda_tags"] = json!(true);
    let mut client = Client::editor(options, None);
    assert_eq!(complete(&mut client), ["zoo", "errand", "project", "work"]);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `C-c C-s` on an agenda line (`org-agenda-schedule`): the calendar
/// opens on the entry's date, and the day picked there goes to the
/// entry's file, which need not be open in the editor.
#[test]
fn schedules_from_the_agenda() {
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let root = workspace("schedule");
    let mut options = clock();
    options["org_agenda_files"] = json!([format!("{}/sub", root.display())]);
    let mut client = Client::with_date_prompt(options);
    client.command("org.agenda.list", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Water plants")).unwrap() as u32;

    // Commands that insert a timestamp have no place in the agenda.
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 4 } });
    let refused = client
        .request_raw("workspace/executeCommand", json!({ "command": "org.timestamp.insert", "arguments": [context] }));
    assert!(refused.is_err());
    let header = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } });
    let refused =
        client.request("workspace/executeCommand", json!({ "command": "org.schedule", "arguments": [header] }));
    assert_eq!(refused, Err("Command not allowed in this line".to_string()));

    // What an answer means, for an input box, as in a file.
    let mut preview = context.clone();
    preview["command"] = json!("org.schedule");
    preview["input"] = json!("+2d");
    let shown =
        client.request("workspace/executeCommand", json!({ "command": "org.date.preview", "arguments": [preview] }));
    assert_eq!(shown, Ok(json!({ "timestamp": "<2026-05-20 Wed>" })));

    let requests = client.command("org.schedule", VIEW, line);
    assert_eq!(methods(&requests), ["window/showDocument"]);
    assert_eq!(requests[0].params["uri"], PROMPT);
    let text = client.view_text(PROMPT);
    assert!(text.ends_with("SCHEDULED Date+time [2026-05-16]:    => <2026-05-16 Sat>\n"), "{text}");

    // A week later, and pick it.
    client.command("org.calendar.week.later", PROMPT, 0);
    let requests = client.command("org.calendar.select", PROMPT, 0);
    let edit = requests.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (uri, edits) = edits_of(edit);
    assert_eq!(uri, format!("file://{}/sub/home.org", root.display()));
    assert_eq!(edit.params["edit"]["documentChanges"][0]["textDocument"]["version"], Value::Null);
    let scheduled = apply(HOME, &edits);
    assert_eq!(scheduled, "* TODO Water plants\nSCHEDULED: <2026-05-23 Sat +1w>\n* DONE Buy milk\n");

    // The editor opens the file to apply the edit, and then changes it.
    // As in Emacs (`org-agenda-show-new-time`), the line stays where it
    // was, with the new date at its end, and so does the cursor.
    client.open(&uri, HOME);
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 2 }, "contentChanges": [{ "text": scheduled }] }),
    );
    client.settle();
    client.received.clear();
    let view = client.refetch_view();
    client.settle();
    let stamped = "  home:       Sched. 2x:  TODO Water p S => Scheduled to <2026-05-23 Sat +1w> ";
    assert_eq!(view.lines().nth(line as usize).unwrap(), stamped);
    // Every line of the entry says so, its Saturday too.
    assert_eq!(view.lines().filter(|shown| shown.contains("S => Scheduled to")).count(), 2, "{view}");
    assert!(client.received.iter().all(|request| request.method != "window/showDocument"));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `j` in the agenda (`org-agenda-goto-date`): the calendar opens on
/// today, and the agenda then shows the week of the day picked there, with
/// the cursor on that day.
#[test]
fn goes_to_a_date_in_the_agenda() {
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let mut client = Client::with_date_prompt(clock());
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", VIEW, 0);
    client.show_view();

    let requests = client.command("org.agenda.goto.date", VIEW, 3);
    assert_eq!(methods(&requests), ["window/showDocument"]);
    let text = client.view_text(PROMPT);
    assert!(text.ends_with("\nDate+time [2026-05-18]:    => <2026-05-18 Mon>\n"), "{text}");

    // Ten days on: Thursday of the next week.
    client.command("org.calendar.week.later", PROMPT, 0);
    for _ in 0..3 {
        client.command("org.calendar.day.later", PROMPT, 0);
    }
    client.received.clear();
    let context = json!({ "textDocument": { "uri": PROMPT }, "position": { "line": 0, "character": 0 } });
    let closed =
        client.request("workspace/executeCommand", json!({ "command": "org.calendar.select", "arguments": [context] }));
    assert_eq!(closed, Ok(json!({ "close": PROMPT })));
    client.settle();
    let view = client.refetch_view();
    client.settle();
    assert!(view.starts_with("Week-agenda (W22):\nMonday     25 May 2026 W22\n"), "{view}");
    let thursday = view.lines().position(|line| line.starts_with("Thursday   28 May 2026")).unwrap();
    let reveal =
        client.received.iter().rev().find(|request| request.method == "window/showDocument").expect("a reveal");
    assert_eq!(reveal.params["selection"]["start"]["line"], thursday as u64);

    // Not in the TODO list, and only in the agenda.
    client.command("org.agenda.todos", VIEW, 0);
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } });
    let refused = client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.goto.date", "arguments": [context] }));
    assert_eq!(refused, Err("The TODO list has no dates to move through".to_string()));
    let context =
        json!({ "textDocument": { "uri": "file:///org/work.org" }, "position": { "line": 1, "character": 0 } });
    let refused = client
        .request_raw("workspace/executeCommand", json!({ "command": "org.agenda.goto.date", "arguments": [context] }));
    assert!(refused.is_err());
    client.shutdown();
}

/// `org-agenda-jump-prefer-future`: `j` reads a day of the month as the
/// option says, apart from the prompts of `org-read-date-prefer-future`.
#[test]
fn goes_to_dates_as_org_agenda_jump_prefer_future_says() {
    for (jump, week) in [(None, "Week-agenda (W23):"), (Some(false), "Week-agenda (W18):")] {
        let mut options = clock();
        if let Some(jump) = jump {
            options["org_agenda_jump_prefer_future"] = json!(jump);
        }
        let mut client = Client::editor(options, None);
        client.open("file:///org/work.org", WORK);
        client.command("org.agenda.list", VIEW, 0);
        client.show_view();
        let context =
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 }, "input": "1" });
        client
            .request("workspace/executeCommand", json!({ "command": "org.agenda.goto.date", "arguments": [context] }))
            .unwrap();
        client.settle();
        let view = client.refetch_view();
        assert!(view.starts_with(week), "{jump:?}: {view}");
        client.shutdown();
    }
}

/// `org-agenda-show-outline-path`: answering where the cursor is in the
/// agenda, the server gives the entry's outline path for the echo area,
/// as Emacs shows it: after the file's name, or with `title` its title,
/// the headlines above it without keyword, priority, tags or link
/// brackets.
#[test]
fn shows_the_outline_path_of_the_agenda_line() {
    const NOTES: &str = "#+TITLE: Work notes\n* Projects\n** TODO [#A] Write [[https://x.org][the report]]   :tag:\n\
                         *** TODO Draft section\n* TODO Top level task\n";
    for (option, expected) in [
        (None, ["work.org/Projects", "work.org/Projects/Write the report", "work.org"]),
        (Some("title"), ["Work notes/Projects", "Work notes/Projects/Write the report", "Work notes"]),
    ] {
        let mut options = clock();
        if let Some(option) = option {
            options["org_agenda_show_outline_path"] = json!(option);
        }
        let mut client = Client::editor(options, None);
        client.open("file:///org/work.org", NOTES);
        client.command("org.agenda.todos", VIEW, 0);
        let text = client.show_view();
        let echo = |client: &mut Client, needle: &str| {
            let line = text.lines().position(|line| line.contains(needle)).unwrap();
            let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
            client.request("org-lsp/agendaCursor", context).unwrap()
        };
        assert_eq!(echo(&mut client, "Write"), json!({ "echo": expected[0] }));
        assert_eq!(echo(&mut client, "Draft"), json!({ "echo": expected[1] }));
        assert_eq!(echo(&mut client, "Top level"), json!({ "echo": expected[2] }));
        assert_eq!(echo(&mut client, "Global list"), Value::Null);
        client.shutdown();
    }
    // Wider than the echo area the editor says it has (`width`, the
    // frame's), it is cut as `org-format-outline-path` cuts it.
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", NOTES);
    client.command("org.agenda.todos", VIEW, 0);
    let text = client.show_view();
    let line = text.lines().position(|line| line.contains("Draft")).unwrap();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 }, "width": 21 });
    assert_eq!(client.request("org-lsp/agendaCursor", context).unwrap(), json!({ "echo": "work.org/Projects/.." }));
    client.shutdown();
    let mut options = clock();
    options["org_agenda_show_outline_path"] = json!(false);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", NOTES);
    client.command("org.agenda.todos", VIEW, 0);
    let text = client.show_view();
    let line = text.lines().position(|line| line.contains("Draft")).unwrap();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    assert_eq!(client.request("org-lsp/agendaCursor", context).unwrap(), Value::Null);
    client.shutdown();
}

/// `org-check-agenda-file`: an agenda file that is not there is asked
/// about before a view is built; `r` removes it from the list for the
/// session, anything else aborts. With
/// `org_agenda_skip_unavailable_files` it is left out without a word.
#[test]
fn asks_about_agenda_files_that_are_not_there() {
    let directory = workspace("unavailable");
    let gone = directory.join("gone.org");
    let mut options = clock();
    options["org_agenda_files"] = json!([directory.join("work.org"), gone]);
    let mut client = Client::editor(options.clone(), None);
    let list = |client: &mut Client, extra: Value| {
        let mut context = json!({});
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": "org.agenda.list", "arguments": [context] }))
    };
    let asked = list(&mut client, json!({})).unwrap();
    let shown = gone.display().to_string();
    assert_eq!(asked["input"]["prompt"], format!("Non-existent agenda file {shown}.  [R]emove from list or [A]bort?"));
    assert_eq!(asked["input"]["context"]["unavailable"], shown);
    let mut answer = asked["input"]["context"].clone();
    answer["input"] = json!("a");
    assert_eq!(list(&mut client, answer.clone()), Err("Abort".to_string()));
    answer["input"] = json!("r");
    let removed = list(&mut client, answer).unwrap();
    assert_eq!(removed["message"], format!("Removed from Org Agenda list: {shown}"));
    client.settle();
    assert!(client.show_view().starts_with("Week-agenda"));
    // Not asked again.
    assert_eq!(list(&mut client, json!({})).unwrap(), Value::Null);
    client.shutdown();

    options["org_agenda_skip_unavailable_files"] = json!(true);
    let mut client = Client::editor(options, None);
    assert_eq!(list(&mut client, json!({})).unwrap(), Value::Null);
    client.shutdown();
}

/// `org-startup-align-all-tables`: a file opened has its tables aligned,
/// an edit the server asks the editor for; `#+STARTUP: noalign` keeps
/// them as they are, `align` aligns them without the option.
#[test]
fn aligns_tables_when_a_file_opens() {
    let mut options = clock();
    options["org_startup_align_all_tables"] = json!(true);
    let mut client = Client::editor(options, None);
    client.received.clear();
    client.open("file:///org/tables.org", "* Data\n| a |bb|\n|ccc|d|\n");
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert_eq!(apply("* Data\n| a |bb|\n|ccc|d|\n", &edits), "* Data\n| a   | bb |\n| ccc | d  |\n");
    client.received.clear();
    client.open("file:///org/kept.org", "#+STARTUP: noalign\n| a |bb|\n");
    client.settle();
    assert!(!client.received.iter().any(|request| request.method == "workspace/applyEdit"));
    client.shutdown();

    let mut client = Client::editor(clock(), None);
    client.received.clear();
    client.open("file:///org/plain.org", "| a |bb|\n");
    client.open("file:///org/asked.org", "#+STARTUP: align\n| a |bb|\n");
    client.settle();
    let edits: Vec<&Request> =
        client.received.iter().filter(|request| request.method == "workspace/applyEdit").collect();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits_of(edits[0]).0, "file:///org/asked.org");
    client.shutdown();
}

/// `org-roam-ref-find`: the references of the nodes offered as org-roam
/// keeps them (a URL without its scheme), in its order; the answer visits
/// the first node with it. `org-roam-promote-entire-buffer` and
/// `org-roam-demote-entire-buffer` change the file at the cursor.
#[test]
fn finds_roam_nodes_by_reference_and_promotes_whole_files() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-refs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = ":PROPERTIES:\n:ID: a1\n:ROAM_REFS: https://example.com/x @key2023\n:END:\n#+title: A\n";
    let b = "* B node\n:PROPERTIES:\n:ID: b1\n:ROAM_REFS: https://example.com/x [cite:@other] http://y.org\n:END:\n";
    std::fs::write(root.join("a.org"), a).unwrap();
    std::fs::write(root.join("b.org"), b).unwrap();
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    let mut client = Client::editor(options, None);
    let b_uri = format!("file://{}", root.join("b.org").display());
    client.open(&b_uri, b);
    let at = json!({ "textDocument": { "uri": b_uri }, "position": { "line": 0, "character": 0 } });
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let asked = run(&mut client, "org.roam.ref.find", &at).unwrap();
    // As `org-roam-ref-read--completions` lists them in Emacs, each once.
    assert_eq!(asked["input"]["completions"], json!(["key2023", "//example.com/x", "//y.org", "other"]));
    let mut answer = asked["input"]["context"].clone();
    answer["input"] = json!("//y.org");
    run(&mut client, "org.roam.ref.find", &answer).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the node");
    assert_eq!(show.params["uri"], b_uri);
    answer["input"] = json!("//example.com/x");
    run(&mut client, "org.roam.ref.find", &answer).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the node");
    assert_eq!(show.params["uri"], format!("file://{}", root.join("a.org").display()));

    run(&mut client, "org.roam.promote", &at).unwrap();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    assert_eq!(
        apply(b, &edits_of(edit).1),
        ":PROPERTIES:\n:ID: b1\n:ROAM_REFS: https://example.com/x [cite:@other] http://y.org\n:END:\n#+title: B node\n"
    );
    let refused = run(&mut client, "org.roam.demote", &at);
    assert_eq!(refused, Err("Wrong type argument: char-or-string-p, nil".to_string()));
    client.shutdown();
}

/// `org-roam-refile`: the subtree at the cursor goes under the node
/// picked, after its subtree, and a file refiled whole is deleted.
/// `org-roam-extract-subtree`: the subtree gets an `ID` and goes to a file
/// of its own, offered as `org_roam_extract_new_file_path` names it.
#[test]
fn refiles_and_extracts_roam_subtrees() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-move-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = ":PROPERTIES:\n:ID: a0\n:END:\n#+title: A\n* First\n:PROPERTIES:\n:ID: f1\n:END:\ntext\n* Second\nmore\n";
    let b = ":PROPERTIES:\n:ID: b1\n:END:\n#+title: B\n* B one\n:PROPERTIES:\n:ID: b2\n:END:\n** B child\n* B two\n";
    let c = ":PROPERTIES:\n:ID: c0\n:END:\n#+title: C\nIntro\n";
    for (name, text) in [("a.org", a), ("b.org", b), ("c.org", c)] {
        std::fs::write(root.join(name), text).unwrap();
    }
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    let capabilities = json!({
        "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        "window": { "showDocument": { "support": true } },
        "general": { "positionEncodings": ["utf-8"] }
    });
    let mut client = Client::start(capabilities, options, None);
    let uri = |name: &str| format!("file://{}", root.join(name).display());
    client.open(&uri("a.org"), a);
    client.open(&uri("c.org"), c);
    let at = |name: &str, line: u32| json!({ "textDocument": { "uri": uri(name) }, "position": { "line": line, "character": 2 } });
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let answered = |asked: &Value, context: &Value, answer: &str| {
        let mut context = context.clone();
        for (key, value) in asked["input"]["context"].as_object().unwrap() {
            context[key] = value.clone();
        }
        context["input"] = json!(answer);
        context
    };

    let asked = run(&mut client, "org.roam.refile", &at("a.org", 4)).unwrap();
    assert_eq!(asked["input"]["prompt"], "Node");
    assert!(asked["input"]["completions"].as_array().unwrap().contains(&json!("B one")));
    let refused = run(&mut client, "org.roam.refile", &answered(&asked, &at("a.org", 4), "First"));
    assert_eq!(refused, Err("Target is the same as current node".to_string()));
    run(&mut client, "org.roam.refile", &answered(&asked, &at("a.org", 4), "B one")).unwrap();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let changes = edit.params["edit"]["documentChanges"].as_array().unwrap();
    let edited = |name: &str, text: &str| {
        let change = changes.iter().find(|change| change["textDocument"]["uri"] == uri(name)).expect("the file");
        apply(text, change["edits"].as_array().unwrap())
    };
    assert_eq!(
        edited("b.org", b),
        ":PROPERTIES:\n:ID: b1\n:END:\n#+title: B\n* B one\n:PROPERTIES:\n:ID: b2\n:END:\n** B child\n\
         ** First\n:PROPERTIES:\n:ID: f1\n:END:\ntext\n* B two\n"
    );
    assert_eq!(edited("a.org", a), ":PROPERTIES:\n:ID: a0\n:END:\n#+title: A\n* Second\nmore\n");

    // Before the first headline, the whole file, and the file goes.
    run(&mut client, "org.roam.refile", &answered(&asked, &at("c.org", 4), "B one")).unwrap();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let changes = edit.params["edit"]["documentChanges"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(
        apply(b, changes[0]["edits"].as_array().unwrap()),
        ":PROPERTIES:\n:ID: b1\n:END:\n#+title: B\n* B one\n:PROPERTIES:\n:ID: b2\n:END:\n** B child\n\
         ** C\n:PROPERTIES:\n:ID: c0\n:END:\nIntro\n* B two\n"
    );
    assert_eq!(changes[1], json!({ "kind": "delete", "uri": uri("c.org") }));

    let asked = run(&mut client, "org.roam.extract", &at("a.org", 9)).unwrap();
    assert_eq!(asked["input"]["prompt"], "Extract node to: ");
    assert_eq!(asked["input"]["value"], "20260518103000-second.org");
    let refused = run(&mut client, "org.roam.extract", &answered(&asked, &at("a.org", 9), "b.org"));
    assert_eq!(refused, Err(format!("{} exists. Aborting", root.join("b.org").display())));
    let refused = run(&mut client, "org.roam.extract", &at("a.org", 0));
    assert_eq!(refused, Err("Already a top-level node".to_string()));
    run(&mut client, "org.roam.extract", &answered(&asked, &at("a.org", 9), "second.org")).unwrap();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    assert_eq!(
        apply(a, &edits_of(edit).1),
        ":PROPERTIES:\n:ID: a0\n:END:\n#+title: A\n* First\n:PROPERTIES:\n:ID: f1\n:END:\ntext\n"
    );
    let extracted = std::fs::read_to_string(root.join("second.org")).unwrap();
    assert!(extracted.starts_with(":PROPERTIES:\n:ID:       "), "{extracted}");
    assert!(extracted.ends_with(":END:\n#+title: Second\nmore\n"), "{extracted}");
    client.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

/// `org-roam-graph`: the Graphviz text of the nodes and links goes to
/// `org_roam_graph_executable`, and the editor shows what it draws; with
/// a count, only the nodes connected to the one at the cursor.
#[cfg(unix)]
#[test]
fn draws_the_roam_graph() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("org-lsp-roam-graph-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("notes")).unwrap();
    // A stand-in for `dot`: the picture is the text it was given.
    let dot = root.join("dot");
    std::fs::write(&dot, "#!/bin/sh\ncp \"$1\" \"$5\"\n").unwrap();
    std::fs::set_permissions(&dot, std::fs::Permissions::from_mode(0o755)).unwrap();
    let a = ":PROPERTIES:\n:ID: a1\n:END:\n#+title: A\nTo [[id:b1][B]].\n";
    let b = ":PROPERTIES:\n:ID: b1\n:END:\n#+title: B\n";
    let c = ":PROPERTIES:\n:ID: c1\n:END:\n#+title: C\nTo [[id:d1][D]].\n";
    let d = ":PROPERTIES:\n:ID: d1\n:END:\n#+title: D\n";
    for (name, text) in [("a.org", a), ("b.org", b), ("c.org", c), ("d.org", d)] {
        std::fs::write(root.join("notes").join(name), text).unwrap();
    }
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.join("notes").display().to_string());
    options["org_roam_graph_executable"] = json!(dot.display().to_string());
    options["org_roam_graph_extra_config"] = json!({ "rankdir": "LR" });
    let mut client = Client::editor(options, None);
    let a_uri = format!("file://{}", root.join("notes").join("a.org").display());
    client.open(&a_uri, a);
    let run = |client: &mut Client, context: Value| {
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.roam.graph", "arguments": [context] }));
        client.settle();
        result
    };
    let picture = |client: &Client| {
        let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the graph");
        assert_eq!(show.params["external"], true);
        let uri = show.params["uri"].as_str().unwrap();
        assert!(uri.ends_with("/graph.svg"), "{uri}");
        std::fs::read_to_string(uri.strip_prefix("file://").unwrap()).unwrap()
    };
    let said = run(&mut client, json!({ "textDocument": { "uri": a_uri }, "position": { "line": 4, "character": 0 } }));
    assert_eq!(said, Ok(json!({ "message": "(org-roam) building graph" })));
    let all = picture(&client);
    assert!(all.starts_with("digraph \"org-roam\" {\nrankdir=LR;\n edge [];\n"), "{all}");
    assert!(all.contains("  \"a1\" -> \"b1\";\n") && all.contains("  \"c1\" -> \"d1\";\n"), "{all}");

    // `C-u`: the nodes connected to the one at the cursor.
    run(
        &mut client,
        json!({ "textDocument": { "uri": a_uri }, "position": { "line": 4, "character": 0 }, "count": 4 }),
    )
    .unwrap();
    let connected = picture(&client);
    assert!(connected.contains("  \"a1\" -> \"b1\";\n") && !connected.contains("c1"), "{connected}");
    client.shutdown();

    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.join("notes").display().to_string());
    options["org_roam_graph_executable"] = json!("no-such-dot-program");
    let mut client = Client::editor(options, None);
    let refused = run(&mut client, json!({}));
    assert_eq!(
        refused,
        Err("Cannot find executable \"no-such-dot-program\" to generate the graph.  Please adjust ‘org-roam-graph-executable’".to_string())
    );
    client.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

/// A keyword with a face of its own (`org_todo_keyword_faces`) is offered
/// in that face when the server asks for a TODO state.
#[test]
fn offers_todo_states_in_their_faces() {
    const URI: &str = "file:///org/faces.org";
    let mut options = clock();
    options["org_todo_keyword_faces"] = json!({ "WAIT": ":foreground orange :weight bold" });
    let mut client = Client::editor(options, None);
    client.open(URI, "#+TODO: TODO(t) WAIT(w) | DONE(d)\n* TODO Call them\n");
    let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 1, "character": 3 } });
    let asked =
        client.request("workspace/executeCommand", json!({ "command": "org.todo", "arguments": [at] })).unwrap();
    assert_eq!(
        asked["input"]["choices"][1],
        json!({ "key": "w", "label": "WAIT", "highlight": "todoKeyword", "face": { "foreground": "orange", "bold": true } })
    );
    assert!(asked["input"]["choices"][0].get("face").is_none(), "TODO has no face of its own");
    client.shutdown();
}

/// `C-c C-t` (`org-todo`) with keys on the keywords: the server asks for
/// a key, and a state that records a note (`@`) asks for its text before
/// it is set. Without keys, the same command cycles.
#[test]
fn selects_todo_states_by_key_and_asks_for_notes() {
    const URI: &str = "file:///org/keys.org";
    const KEYS: &str = "#+TODO: TODO(t) WAIT(w@/!) | DONE(d!)\n* TODO Call them\n";
    let mut client = Client::editor(clock(), None);
    let mut text = KEYS.to_string();
    client.open(URI, KEYS);
    let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 1, "character": 3 } });
    let run = |client: &mut Client, extra: Value| {
        let mut context = at.clone();
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": "org.todo", "arguments": [context] })).unwrap()
    };

    let asked = run(&mut client, json!({}));
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(asked["input"]["prompt"], "Select a TODO state");
    // Each keyword in its face, as `org-fast-todo-selection` shows it.
    assert_eq!(
        asked["input"]["choices"],
        json!([
            { "key": "t", "label": "TODO", "highlight": "todoKeyword" },
            { "key": "w", "label": "WAIT", "highlight": "todoKeyword" },
            { "key": "d", "label": "DONE", "highlight": "todoKeyword.done" },
            { "key": " ", "label": "clear" },
        ])
    );

    // WAIT wants a note: nothing changes until its text comes.
    client.received.clear();
    let asked = run(&mut client, json!({ "input": "w" }));
    client.settle();
    assert_eq!(asked["input"]["kind"], "note");
    assert_eq!(asked["input"]["prompt"], "Note for state change from \"TODO\" to \"WAIT\"");
    assert_eq!(asked["input"]["context"], json!({ "state": "WAIT" }));
    assert!(client.received.is_empty(), "no edit yet");
    client.edit("org.todo", URI, (1, 3), json!({ "input": "Waiting for Bob", "state": "WAIT" }), &mut text);
    assert_eq!(
        text,
        "#+TODO: TODO(t) WAIT(w@/!) | DONE(d!)\n* WAIT Call them\n- State \"WAIT\"       from \"TODO\"       [2026-05-18 Mon 10:30] \\\\\n  Waiting for Bob"
    );
    // A key that selects nothing changes nothing.
    client.received.clear();
    assert_eq!(run(&mut client, json!({ "input": "x" })), Value::Null);
    client.settle();
    assert!(client.received.is_empty());

    // Without keys, `org.todo` cycles.
    const PLAIN: &str = "file:///org/plain.org";
    let mut plain = "* TODO Plain\n".to_string();
    client.open(PLAIN, &plain.clone());
    client.edit("org.todo", PLAIN, (0, 0), json!({}), &mut plain);
    assert_eq!(plain, "* DONE Plain\n");
    // A repeating entry records the time of the repeat, and asks nothing.
    const REPEAT: &str = "file:///org/repeat.org";
    let mut repeat = "* TODO Water\nSCHEDULED: <2026-05-16 Sat +1w>\n".to_string();
    client.open(REPEAT, &repeat.clone());
    let requests = client.edit("org.todo", REPEAT, (0, 0), json!({}), &mut repeat);
    assert!(methods(&requests).contains(&"workspace/applyEdit"), "changed at once");
    assert!(repeat.contains("SCHEDULED: <2026-05-23 Sat +1w>"), "{repeat}");
    client.shutdown();
}

/// `org-use-fast-todo-selection`: `expert` asks for the key with the keys
/// in the prompt, as Emacs's message has them, each sequence in braces;
/// `false` goes to the next state, keys or not.
#[test]
fn fast_todo_selection_as_set() {
    const URI: &str = "file:///org/fast.org";
    const TEXT: &str = "#+TODO: TODO(t) | DONE(d)\n#+TODO: REPORT(r) BUG(b) | FIXED(f)\n* TODO Call\n";
    let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 2, "character": 3 } });
    let mut options = clock();
    options["org_use_fast_todo_selection"] = json!("expert");
    let mut client = Client::editor(options, None);
    client.open(URI, TEXT);
    let asked = client
        .request("workspace/executeCommand", json!({ "command": "org.todo", "arguments": [at.clone()] }))
        .unwrap();
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(asked["input"]["expert"], true);
    assert_eq!(
        asked["input"]["prompt"],
        "[a-z..]:Set [SPC]:clear\n{[t] TODO [d] DONE }{[r] REPORT [b] BUG [f] FIXED }"
    );
    client.shutdown();

    let mut options = clock();
    options["org_use_fast_todo_selection"] = json!(false);
    let mut client = Client::editor(options, None);
    let mut text = TEXT.to_string();
    client.open(URI, TEXT);
    client.edit("org.todo", URI, (2, 3), json!({}), &mut text);
    assert!(text.contains("* DONE Call"), "{text}");
    client.shutdown();
}

/// `C-c C-w` (`org-refile`): the targets come from `refileTargets`; the
/// subtree moves under the one picked, also into a file the editor does
/// not have open. From the agenda every target names its file.
#[test]
fn refiles_entries_between_files() {
    let root = workspace("refile");
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string(), root.join("sub").display().to_string()]);
    options["org_refile_targets"] = json!([{ "files": "agenda", "level": 1 }]);
    let mut client = Client::editor(options, None);
    let work = format!("file://{}/work.org", root.display());
    client.open(&work, WORK);
    let call = json!({ "textDocument": { "uri": work }, "position": { "line": 3, "character": 4 } });

    let asked =
        client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [call] })).unwrap();
    assert_eq!(asked["input"]["kind"], "choice");
    assert_eq!(asked["input"]["prompt"], "Refile subtree \"Call the client\" to");
    let names: Vec<&str> =
        asked["input"]["choices"].as_array().unwrap().iter().map(|choice| choice["label"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "Write report",
            "Call the client",
            "Meeting <2026-05-19 Tue 14:00-15:00>",
            "Water plants (home.org)",
            "Buy milk (home.org)"
        ]
    );

    // home.org is not open in the editor.
    let home = format!("file://{}/sub/home.org", root.display());
    let mut answer = call.clone();
    answer["input"] = json!("Water plants (home.org)");
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [answer] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let changes = edit.params["edit"]["documentChanges"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(
        (changes[0]["textDocument"]["uri"].as_str(), changes[0]["textDocument"]["version"].as_i64()),
        (Some(work.as_str()), Some(1))
    );
    assert_eq!(
        (changes[1]["textDocument"]["uri"].as_str(), changes[1]["textDocument"]["version"].as_i64()),
        (Some(home.as_str()), None)
    );
    assert_eq!(
        apply(WORK, changes[0]["edits"].as_array().unwrap()),
        "#+CATEGORY: work\n* TODO [#A] Write report :office:\nSCHEDULED: <2026-05-18 Mon 09:00>\n* Meeting <2026-05-19 Tue 14:00-15:00>\n"
    );
    assert_eq!(
        apply(HOME, changes[1]["edits"].as_array().unwrap()),
        "* TODO Water plants\nSCHEDULED: <2026-05-16 Sat +1w>\n** TODO Call [[https://example.com][the client]]\nDEADLINE: <2026-05-20 Wed>\n* DONE Buy milk\n"
    );

    // From the TODO list: no file is the current one.
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.view_text(VIEW);
    let line = view.lines().position(|line| line.contains("Water plants")).unwrap();
    let at = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    let asked =
        client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [at] })).unwrap();
    assert_eq!(asked["input"]["prompt"], "Refile to");
    assert_eq!(asked["input"]["choices"][0]["label"], "Write report (work.org)");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// Run a command at `at` of `uri`, apply the edit it asks for to `text`
/// as an editor would, and return its result.
fn run_edit(client: &mut Client, command: &str, uri: &str, at: (u32, u32), extra: Value, text: &mut String) -> Value {
    client.received.clear();
    let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": at.0, "character": at.1 } });
    for (key, value) in extra.as_object().into_iter().flatten() {
        context[key] = value.clone();
    }
    let result = client
        .request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
        .unwrap_or_else(|error| panic!("{command} failed: {error}"));
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").cloned();
    if let Some(request) = edit {
        let (file, edits) = edits_of(&request);
        *text = apply(text, &edits);
        client.file_version += 1;
        client.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": file, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
        );
        client.settle();
    }
    result
}

/// `C-c C-x C-s` (`org-archive-subtree`): the subtree goes to the archive
/// file, which is written when no editor has it open, and `$` does the
/// same from the agenda, where the archive file is an edit left unsaved
/// (`org-archive-subtree-save-file-p` is `from-org`). `C-c C-x a` tags a
/// subtree as archived, and `C-u C-c C-x C-s` asks about each subtree
/// without open TODO items.
#[test]
fn archives_subtrees() {
    let root = workspace("archive");
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    let mut client = Client::editor(options, None);
    let work = format!("file://{}/work.org", root.display());
    let mut text = WORK.to_string();
    client.open(&work, &text);

    let result = run_edit(&mut client, "org.archive.subtree", &work, (3, 4), json!({}), &mut text);
    let archive = root.join("work.org_archive");
    assert_eq!(result, json!({ "message": format!("Subtree archived in file: {}", archive.display()) }));
    assert_eq!(
        text,
        "#+CATEGORY: work\n* TODO [#A] Write report :office:\nSCHEDULED: <2026-05-18 Mon 09:00>\n* Meeting <2026-05-19 Tue 14:00-15:00>\n"
    );
    assert_eq!(
        std::fs::read_to_string(&archive).unwrap(),
        format!(
            "#    -*- mode: org -*-\n\n\nArchived entries from file {}/work.org\n\n\n\
             * TODO Call [[https://example.com][the client]]\nDEADLINE: <2026-05-20 Wed>\n:PROPERTIES:\n\
             :ARCHIVE_TIME: 2026-05-18 Mon 10:30\n:ARCHIVE_FILE: {}/work.org\n:ARCHIVE_CATEGORY: work\n\
             :ARCHIVE_TODO: TODO\n:END:\n",
            root.display(),
            root.display()
        )
    );

    // `$` on an agenda line.
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Write report")).unwrap() as u32;
    let before = std::fs::read_to_string(&archive).unwrap();
    run_edit(&mut client, "org.archive.subtree", VIEW, (line, 0), json!({}), &mut text);
    assert_eq!(text, "#+CATEGORY: work\n* Meeting <2026-05-19 Tue 14:00-15:00>\n");
    assert_eq!(std::fs::read_to_string(&archive).unwrap(), before, "not saved from the agenda");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").unwrap();
    let changes = edit.params["edit"]["documentChanges"].as_array().unwrap();
    let to_archive = changes
        .iter()
        .find(|change| change["textDocument"]["uri"] == format!("file://{}", archive.display()))
        .expect("an edit of the archive");
    assert_eq!(to_archive["textDocument"]["version"], Value::Null);
    let archived = apply(&before, to_archive["edits"].as_array().unwrap());
    assert!(archived.contains("\n* TODO [#A] Write report :office:\n"), "{archived}");
    assert!(!client.refetch_view().contains("Write report"));

    // The tag, on and off.
    let result = run_edit(&mut client, "org.archive.tag", &work, (1, 0), json!({}), &mut text);
    assert_eq!(result, json!({ "message": "Subtree archived" }));
    assert!(text.lines().nth(1).unwrap().ends_with(" :ARCHIVE:"), "{text}");
    run_edit(&mut client, "org.archive.tag", &work, (1, 0), json!({}), &mut text);
    assert_eq!(text, "#+CATEGORY: work\n* Meeting <2026-05-19 Tue 14:00-15:00>\n");

    // One question at a time, the answers so far in the context.
    let done = format!("file://{}/done.org", root.display());
    let mut text = "Intro\n* DONE A\n* TODO B\n* DONE C\n".to_string();
    client.open(&done, &text);
    let asked = run_edit(&mut client, "org.archive.done", &done, (0, 0), json!({}), &mut text);
    assert_eq!(asked["input"]["prompt"], "Move subtree to archive? (no open TODO items)");
    assert_eq!(asked["input"]["context"], json!({ "answers": "" }));
    let asked =
        run_edit(&mut client, "org.archive.done", &done, (0, 0), json!({ "input": "n", "answers": "" }), &mut text);
    assert_eq!(asked["input"]["context"], json!({ "answers": "n" }));
    let result =
        run_edit(&mut client, "org.archive.done", &done, (0, 0), json!({ "input": "y", "answers": "n" }), &mut text);
    assert_eq!(result, json!({ "message": "1 trees archived" }));
    assert_eq!(text, "Intro\n* DONE A\n* TODO B\n");
    assert!(std::fs::read_to_string(root.join("done.org_archive")).unwrap().contains("* DONE C\n"));
    // `true`: saved from the agenda too, the archive written.
    client.shutdown();
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    options["org_archive_subtree_save_file_p"] = json!(true);
    let mut client = Client::editor(options, None);
    let mut text = "* TODO Again\n* Meeting <2026-05-19 Tue 14:00-15:00>\n".to_string();
    client.open(&work, &text);
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Again")).unwrap() as u32;
    run_edit(&mut client, "org.archive.subtree", VIEW, (line, 0), json!({}), &mut text);
    assert_eq!(text, "* Meeting <2026-05-19 Tue 14:00-15:00>\n");
    assert!(std::fs::read_to_string(&archive).unwrap().contains("\n* TODO Again\n"));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// Unlike Emacs, an archive file the file names outside its directory,
/// hidden, or not named as Org files are asks first (`Archive to FILE?`):
/// no writes nothing, yes archives there, and a yes to one file is not
/// one to another. The bulk action `$` asks the same, and goes on with
/// the entries left.
#[test]
fn asks_before_archiving_outside_the_file_s_directory() {
    let root = workspace("archive-ask");
    let outside = workspace("archive-ask-outside");
    let keys = outside.join("authorized_keys");
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    let mut client = Client::editor(options, None);
    let work = format!("file://{}/work.org", root.display());
    let original = format!(
        "* TODO Keys\n:PROPERTIES:\n:ARCHIVE: {}::\n:END:\nkey line\n\
         * TODO Hidden\n:PROPERTIES:\n:ARCHIVE: .old/done.org::\n:END:\n\
         * TODO Text\n:PROPERTIES:\n:ARCHIVE: notes.txt::\n:END:\n\
         * TODO Below\n:PROPERTIES:\n:ARCHIVE: old/done.org::\n:END:\n",
        keys.display()
    );
    let mut text = original.clone();
    client.open(&work, &text);
    // A path as the question shows it: `~` for the home directory.
    let shown = |path: &std::path::Path| {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        match home.as_deref().and_then(|home| path.strip_prefix(home).ok()) {
            Some(rest) => format!("~/{}", rest.display()),
            None => path.display().to_string(),
        }
    };
    let ask = |client: &mut Client, line: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": work }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client
            .request("workspace/executeCommand", json!({ "command": "org.archive.subtree", "arguments": [context] }));
        client.settle();
        result
    };
    let asked = ask(&mut client, 0, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], format!("Archive to {}? ", shown(&keys)));
    let question = asked["input"]["context"].clone();
    assert_eq!(question["step"], "archive-to");
    assert_eq!(question["targets"], json!([keys.display().to_string()]));
    // No: nothing is written.
    let mut answer = question.clone();
    answer["input"] = json!("n");
    assert_eq!(ask(&mut client, 0, answer), Err("Abort".to_string()));
    assert!(!keys.exists());
    assert!(!client.received.iter().any(|request| request.method == "workspace/applyEdit"));
    // A yes to that file is not one to another entry's.
    let mut answer = question.clone();
    answer["input"] = json!("y");
    let other = ask(&mut client, 5, answer.clone()).unwrap();
    assert_eq!(other["input"]["prompt"], format!("Archive to {}? ", shown(&root.join(".old/done.org"))));
    assert!(!root.join(".old").exists());
    let text_file = ask(&mut client, 10, json!({})).unwrap();
    assert!(text_file["input"]["prompt"].as_str().unwrap().ends_with("/notes.txt? "), "{text_file}");
    // Yes: archived there.
    let result = run_edit(&mut client, "org.archive.subtree", &work, (0, 0), answer, &mut text);
    assert_eq!(result["message"], format!("Subtree archived in file: {}", keys.display()), "{result}");
    assert!(std::fs::read_to_string(&keys).unwrap().contains("* TODO Keys\n"));
    assert!(!text.contains("Keys"));
    // Below the file's directory, named as Org files are: not asked.
    let line = text.lines().position(|line| line == "* TODO Below").unwrap() as u32;
    let result = run_edit(&mut client, "org.archive.subtree", &work, (line, 0), json!({}), &mut text);
    assert!(result["message"].as_str().unwrap().starts_with("Subtree archived in file: "), "{result}");
    assert!(root.join("old/done.org").exists());

    // `$` on marked entries: asked once for the file, then done.
    std::fs::remove_file(&keys).unwrap();
    let mut text = original.clone();
    std::fs::write(root.join("tasks.org"), &text).unwrap();
    let tasks = format!("file://{}/tasks.org", root.display());
    client.open(&tasks, &text);
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Keys") && line.contains("tasks")).unwrap() as u32;
    client.command("org.agenda.bulk.mark", VIEW, line);
    let bulk = |client: &mut Client, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request(
            "workspace/executeCommand",
            json!({ "command": "org.agenda.bulk.action", "arguments": [context] }),
        );
        client.settle();
        result
    };
    let menu = bulk(&mut client, json!({})).unwrap();
    let asked =
        bulk(&mut client, json!({ "step": "action", "input": "$", "answers": menu["input"]["context"]["answers"] }))
            .unwrap();
    assert_eq!(asked["input"]["prompt"], format!("Archive to {}? ", shown(&keys)));
    let mut answer = asked["input"]["context"].clone();
    answer["input"] = json!("n");
    assert_eq!(bulk(&mut client, answer.clone()), Err("Abort".to_string()));
    assert!(!keys.exists());
    answer["input"] = json!("y");
    let done = bulk(&mut client, answer).unwrap();
    assert_eq!(done["message"], "Acted on 1 entries");
    assert!(std::fs::read_to_string(&keys).unwrap().contains("* TODO Keys\n"));
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").unwrap();
    let (_, edits) = edits_of(edit);
    text = apply(&text, &edits);
    assert!(!text.contains("Keys"), "{text}");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(outside).unwrap();
}

/// From the agenda, a new archive file is made by the edit (a `create`
/// resource operation) and left unsaved, when the client can make files.
#[test]
fn archives_from_the_agenda_to_a_new_file_left_unsaved() {
    let root = workspace("archive-new");
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    let capabilities = json!({
        "workspace": {
            "textDocumentContent": { "dynamicRegistration": true },
            "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create"] }
        },
        "window": { "showDocument": { "support": true } },
        "general": { "positionEncodings": ["utf-8"] }
    });
    let mut client = Client::start(capabilities, options, None);
    let work = format!("file://{}/work.org", root.display());
    client.open(&work, "* TODO Old\n");
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Old")).unwrap() as u32;
    client.received.clear();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    client
        .request("workspace/executeCommand", json!({ "command": "org.archive.subtree", "arguments": [context] }))
        .unwrap();
    client.settle();
    let archive = root.join("work.org_archive");
    assert!(!archive.exists(), "not written");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").unwrap();
    let changes = edit.params["edit"]["documentChanges"].as_array().unwrap();
    let archive_uri = format!("file://{}", archive.display());
    assert_eq!(changes[0], json!({ "kind": "create", "uri": archive_uri }));
    let made = changes.iter().find(|change| change["textDocument"]["uri"] == archive_uri).unwrap();
    assert!(made["edits"][0]["newText"].as_str().unwrap().contains("* TODO Old\n"));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A client told not to make files (`create_files`, as the Vim plugin
/// says for coc.nvim) has the new archive file written for it.
#[test]
fn archives_to_a_new_file_written_when_told_not_to_make_files() {
    let root = workspace("archive-new-written");
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    options["create_files"] = json!(false);
    let capabilities = json!({
        "workspace": {
            "textDocumentContent": { "dynamicRegistration": true },
            "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create"] }
        },
        "window": { "showDocument": { "support": true } },
        "general": { "positionEncodings": ["utf-8"] }
    });
    let mut client = Client::start(capabilities, options, None);
    let work = format!("file://{}/work.org", root.display());
    client.open(&work, "* TODO Old\n");
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Old")).unwrap() as u32;
    client.received.clear();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    client
        .request("workspace/executeCommand", json!({ "command": "org.archive.subtree", "arguments": [context] }))
        .unwrap();
    client.settle();
    let archive = std::fs::read_to_string(root.join("work.org_archive")).unwrap();
    assert!(archive.ends_with(":END:\n") && archive.contains("* TODO Old\n"), "{archive}");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").unwrap();
    assert!(!edit.params.to_string().contains("\"create\""), "{:?}", edit.params);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// The bulk action `$` makes the new archive file too: its staged edits
/// keep the `create` they were made with.
#[test]
fn bulk_archives_to_a_new_file() {
    let root = workspace("bulk-archive-new");
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    let capabilities = json!({
        "workspace": {
            "textDocumentContent": { "dynamicRegistration": true },
            "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create"] }
        },
        "window": { "showDocument": { "support": true } },
        "general": { "positionEncodings": ["utf-8"] }
    });
    let mut client = Client::start(capabilities, options, None);
    let work = format!("file://{}/work.org", root.display());
    client.open(&work, "* TODO Old\n* TODO New\n");
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Old")).unwrap() as u32;
    client.command("org.agenda.bulk.mark", VIEW, line);
    let run = |client: &mut Client, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request(
            "workspace/executeCommand",
            json!({ "command": "org.agenda.bulk.action", "arguments": [context] }),
        );
        client.settle();
        result.unwrap()
    };
    let asked = run(&mut client, json!({}));
    let done =
        run(&mut client, json!({ "step": "action", "input": "$", "answers": asked["input"]["context"]["answers"] }));
    assert_eq!(done["message"], "Acted on 1 entries");
    let archive_uri = format!("file://{}", root.join("work.org_archive").display());
    let edits: Vec<&Request> =
        client.received.iter().filter(|request| request.method == "workspace/applyEdit").collect();
    let made = edits
        .iter()
        .find_map(|edit| {
            let changes = edit.params["edit"]["documentChanges"].as_array()?;
            (changes[0] == json!({ "kind": "create", "uri": archive_uri })).then(|| changes[1].clone())
        })
        .unwrap_or_else(|| panic!("no edit makes the archive: {edits:?}"));
    assert_eq!(made["textDocument"]["uri"], archive_uri);
    assert!(made["edits"][0]["newText"].as_str().unwrap().contains("* TODO Old\n"));
    let source = edits.iter().find(|edit| edit.params["edit"].to_string().contains(&format!("\"{work}\""))).unwrap();
    let (_, changes) = edits_of(source);
    assert_eq!(apply("* TODO Old\n* TODO New\n", &changes), "* TODO New\n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A client that runs no command from a key and does nothing with a
/// command's result (Zed): with `commandActions` the commands are code
/// actions, the agenda among them, and with `messagePrompts` what they ask
/// is asked with `window/showMessageRequest`, a button a choice.
/// A client without org-lsp's editor code (a plain LSP client: Neovim's
/// own, Helix): the standard token types, which editors color unasked;
/// questions asked with buttons; the agenda an Org file, with its
/// commands as code actions.
#[test]
fn a_plain_client_gets_standard_tokens_prompts_and_an_org_agenda() {
    let capabilities = json!({
        "experimental": { "orgClient": false },
        "window": { "showDocument": { "support": true }, "showMessage": {} },
    });
    let mut client = Client::start(capabilities, clock(), None);
    let legend = client.initialize["capabilities"]["semanticTokensProvider"]["legend"].clone();
    let types: Vec<&str> = legend["tokenTypes"].as_array().unwrap().iter().map(|ty| ty.as_str().unwrap()).collect();
    assert!(types.contains(&"keyword") && types.contains(&"function") && !types.contains(&"headline"), "{types:?}");
    const WORK_URI: &str = "file:///org/work.org";
    client.open(WORK_URI, WORK);
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": WORK_URI } })).unwrap();
    let data = tokens["data"].as_array().unwrap();
    assert!(data.chunks(5).all(|token| (token[3].as_u64().unwrap() as usize) < types.len()));
    // `* TODO`: the stars of a level 1 headline, as `outline-1`, and the
    // keyword.
    let (stars, todo) = (&data[5..10], &data[10..15]);
    assert_eq!(types[stars[3].as_u64().unwrap() as usize], "function");
    assert_eq!(types[todo[3].as_u64().unwrap() as usize], "keyword");

    // The agenda menu asks with buttons; the agenda is an Org file.
    client.choice = Some("Agenda for the current week or day [a]".to_string());
    let requests = client.command("org.agenda.dispatch", WORK_URI, 1);
    assert!(requests.iter().any(|request| request.method == "window/showMessageRequest"), "{requests:?}");
    let shown = requests.iter().find(|request| request.method == "window/showDocument").expect("the agenda shown");
    let agenda_uri = shown.params["uri"].as_str().unwrap().to_string();
    assert!(agenda_uri.ends_with("/Agenda.org"), "{agenda_uri}");
    let agenda_text = std::fs::read_to_string(agenda_uri.trim_start_matches("file://")).unwrap();
    client.open(&agenda_uri, &agenda_text);
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": agenda_uri } })).unwrap();
    assert!(!tokens["data"].as_array().unwrap().is_empty());
    // On its lines, every command of the agenda's: the entry's first.
    let kinds = |client: &mut Client, line: usize| -> Vec<String> {
        let actions = client
            .request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": agenda_uri },
                    "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } },
                    "context": { "diagnostics": [] }
                }),
            )
            .unwrap();
        actions.as_array().unwrap().iter().map(|action| action["kind"].as_str().unwrap().to_string()).collect()
    };
    let line = agenda_text.lines().position(|line| line.contains("Write report")).unwrap();
    let on_entry = kinds(&mut client, line);
    for kind in [
        "org.todo",
        "org.schedule",
        "org.tags.set",
        "org.agenda.bulk.mark",
        "org.agenda.later",
        "org.agenda.filter",
        "org.agenda.dispatch",
    ] {
        assert!(on_entry.iter().any(|offered| offered == kind), "{kind} in {on_entry:?}");
    }
    let position = |kind: &str| on_entry.iter().position(|offered| offered == kind).unwrap();
    assert!(position("org.todo") < position("org.agenda.later"), "{on_entry:?}");
    // Not those that need the editor's code.
    for kind in ["org.agenda.follow", "org.agenda.columns", "org.agenda.goto.other"] {
        assert!(!on_entry.iter().any(|offered| offered == kind), "{kind} in {on_entry:?}");
    }
    // Off an entry, the view's alone.
    let on_header = kinds(&mut client, 0);
    assert!(on_header.iter().any(|offered| offered == "org.agenda.later"), "{on_header:?}");
    assert!(!on_header.iter().any(|offered| offered == "org.todo"), "{on_header:?}");
    client.shutdown();
}

/// A plain client that shows no message requests but opens documents
/// (Helix, with `message_requests` off and `show_document` on): the
/// agenda menu is a code action, its choices come first in the code
/// actions until one is picked, and a rename with a choice's key answers
/// too.
#[test]
fn a_client_without_message_requests_answers_from_the_code_actions() {
    let mut options = clock();
    options["show_document"] = json!(true);
    options["message_requests"] = json!(false);
    let mut client = Client::start(json!({ "experimental": { "orgClient": false } }), options, None);
    const WORK_URI: &str = "file:///org/work.org";
    client.open(WORK_URI, WORK);
    let actions = |client: &mut Client| -> Vec<Value> {
        let actions = client
            .request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": WORK_URI },
                    "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 0 } },
                    "context": { "diagnostics": [] }
                }),
            )
            .unwrap();
        actions.as_array().unwrap().clone()
    };
    let kinds = |actions: &[Value]| -> Vec<String> {
        actions.iter().map(|action| action["kind"].as_str().unwrap().to_string()).collect()
    };
    let offered = kinds(&actions(&mut client));
    for kind in ["org.agenda.dispatch", "org.capture", "org.schedule", "org.tags.set"] {
        assert!(offered.iter().any(|offered| offered == kind), "{kind} in {offered:?}");
    }

    let requests = client.command("org.agenda.dispatch", WORK_URI, 1);
    assert!(!methods(&requests).contains(&"window/showMessageRequest"), "{:?}", methods(&requests));
    let said: Vec<&str> = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "window/showMessage")
        .filter_map(|notification| notification.params["message"].as_str())
        .collect();
    assert!(said.contains(&"Press key for agenda command: pick the answer from the code actions"), "{said:?}");
    // The choices first, then what applies at the cursor.
    let offered = actions(&mut client);
    assert_eq!(offered[0]["title"], "Agenda for the current week or day [a]");
    assert_eq!(offered[0]["kind"], "org.answer");
    assert!(kinds(&offered).iter().any(|kind| kind == "org.todo"), "{:?}", kinds(&offered));
    let command = offered[0]["command"].clone();
    client.received.clear();
    client
        .request(
            "workspace/executeCommand",
            json!({ "command": command["command"], "arguments": command["arguments"] }),
        )
        .unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("agenda shown");
    let agenda = shown.params["uri"].as_str().unwrap().to_string();
    assert!(agenda.ends_with("/Agenda.org"), "{agenda}");
    assert!(std::fs::read_to_string(agenda.trim_start_matches("file://")).unwrap().starts_with("Week-agenda"));
    // Answered, the choices are gone.
    assert!(!kinds(&actions(&mut client)).iter().any(|kind| kind == "org.answer"));

    // A rename with the choice's key answers as well.
    client.command("org.agenda.dispatch", WORK_URI, 1);
    let rename = json!({
        "textDocument": { "uri": WORK_URI }, "position": { "line": 1, "character": 0 }, "newName": "t"
    });
    client.request("textDocument/rename", rename).unwrap();
    client.settle();
    let text = std::fs::read_to_string(agenda.trim_start_matches("file://")).unwrap();
    assert!(text.starts_with("Global list of TODO items"), "{text}");
    client.shutdown();
}

/// `command_actions` left on in a client without org-lsp's editor code:
/// the agenda is still an Org file in a place of its own, with its
/// commands as code actions; Zed's way (the keys through the command
/// port) is for Zed's extension.
#[test]
fn command_actions_leave_a_plain_client_its_agenda_actions() {
    let mut options = clock();
    options["command_actions"] = json!(true);
    let state = std::env::temp_dir().join(format!("org-lsp-plain-state-{}", std::process::id()));
    options["command_script"] = json!(state.join("agenda-command"));
    let capabilities = json!({
        "experimental": { "orgClient": false },
        "window": { "showDocument": { "support": true }, "showMessage": {} },
    });
    let mut client = Client::start(capabilities, options, None);
    const WORK_URI: &str = "file:///org/work.org";
    client.open(WORK_URI, WORK);
    let requests = client.command("org.agenda.list", WORK_URI, 1);
    let shown = requests.iter().find(|request| request.method == "window/showDocument").expect("the agenda shown");
    let agenda_uri = shown.params["uri"].as_str().unwrap().to_string();
    assert!(agenda_uri.ends_with("/Agenda.org"), "{agenda_uri}");
    assert!(!agenda_uri.contains("org-lsp-plain-state"), "{agenda_uri}");
    let agenda_text = std::fs::read_to_string(agenda_uri.trim_start_matches("file://")).unwrap();
    client.open(&agenda_uri, &agenda_text);
    let actions = client
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": agenda_uri },
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                "context": { "diagnostics": [] }
            }),
        )
        .unwrap();
    let kinds: Vec<&str> = actions.as_array().unwrap().iter().filter_map(|action| action["kind"].as_str()).collect();
    assert!(kinds.contains(&"org.agenda.later"), "{kinds:?}");
    client.shutdown();
    let _ = std::fs::remove_dir_all(state);
}

/// What a client without keys (Helix) runs from its code actions where
/// Emacs has `C-c C-c` or `C-c C-o`: Babel on an inline source block and a
/// `#+CALL:` line, a link followed, and a formula only Emacs computes
/// recalculated.
#[test]
fn offers_babel_links_and_emacs_formulas_as_actions() {
    let capabilities = json!({
        "experimental": { "orgClient": false },
        "window": { "showDocument": { "support": true }, "showMessage": {} },
    });
    let mut client = Client::start(capabilities, clock(), None);
    const NOTES_URI: &str = "file:///org/notes.org";
    let text = "* Notes\nTwo is src_elisp{(+ 1 1)} here.\n#+CALL: double(n=2)\nSee [[https://orgmode.org][Org]].\n\
| 1 | |\n#+TBLFM: $2='(+ $1 1)\n";
    client.open(NOTES_URI, text);
    let kinds = |client: &mut Client, line: u32, character: u32| -> Vec<String> {
        let at = json!({ "line": line, "character": character });
        let actions = client
            .request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": NOTES_URI },
                    "range": { "start": at, "end": at },
                    "context": { "diagnostics": [] }
                }),
            )
            .unwrap();
        actions.as_array().unwrap().iter().map(|action| action["kind"].as_str().unwrap().to_string()).collect()
    };
    let has = |kinds: &[String], kind: &str| kinds.iter().any(|offered| offered == kind);
    let inline = kinds(&mut client, 1, 12);
    assert!(has(&inline, "org.babel.execute"), "{inline:?}");
    let call = kinds(&mut client, 2, 3);
    assert!(has(&call, "org.babel.execute"), "{call:?}");
    let link = kinds(&mut client, 3, 8);
    assert!(has(&link, "org.open") && !has(&link, "org.babel.execute"), "{link:?}");
    assert!(!has(&kinds(&mut client, 0, 3), "org.open"));
    let formula = kinds(&mut client, 5, 3);
    assert_eq!(formula.iter().filter(|kind| *kind == "org.table.recalculate").count(), 1, "{formula:?}");
    client.shutdown();
}

#[test]
fn offers_commands_as_actions_and_asks_with_buttons() {
    let mut options = clock();
    options["org_todo_keywords"] = json!(["TODO(t)", "WAIT(w)", "|", "DONE(d)"]);
    options["command_actions"] = json!(true);
    options["message_prompts"] = json!(true);
    options["virtual_documents"] = json!(false);
    let state = std::env::temp_dir().join(format!("org-lsp-state-{}", std::process::id()));
    let script_path = state.join("org-lsp").join("agenda-command");
    options["command_script"] = json!(script_path);
    let capabilities = json!({
        "workspace": { "workspaceEdit": { "documentChanges": true } },
        "window": { "showDocument": { "support": true } },
        "general": { "positionEncodings": ["utf-8"] }
    });
    let mut client = Client::start(capabilities.clone(), options.clone(), None);
    // The server follows the cursor through document highlights.
    assert_eq!(client.initialize["capabilities"]["documentHighlightProvider"], true);
    const WORK_URI: &str = "file:///org/work.org";
    let mut text = WORK.to_string();
    client.open(WORK_URI, &text);
    let kinds = |client: &mut Client, uri: &str, line: u32, only: Value| -> Vec<String> {
        let actions = client
            .request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": uri },
                    "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } },
                    "context": { "diagnostics": [], "only": only }
                }),
            )
            .unwrap();
        actions.as_array().unwrap().iter().map(|action| action["kind"].as_str().unwrap().to_string()).collect()
    };
    let offered = kinds(&mut client, WORK_URI, 1, json!(["org"]));
    for kind in ["org.todo", "org.priority", "org.refile", "org.agenda.list", "org.agenda.todos", "org.capture"] {
        assert!(offered.iter().any(|offered| offered == kind), "{kind} in {offered:?}");
    }
    // The empty kind is above all the others.
    assert_eq!(kinds(&mut client, WORK_URI, 1, json!(["", "quickfix"])), offered);

    // `org.todo` asks with buttons, and the one picked runs it again.
    client.choice = Some("WAIT [w]".to_string());
    client.received.clear();
    let context = json!({ "textDocument": { "uri": WORK_URI }, "position": { "line": 1, "character": 0 } });
    client.request("workspace/executeCommand", json!({ "command": "org.todo", "arguments": [context] })).unwrap();
    client.settle();
    let asked = client.received.iter().find(|request| request.method == "window/showMessageRequest").expect("asked");
    let titles: Vec<&str> =
        asked.params["actions"].as_array().unwrap().iter().map(|action| action["title"].as_str().unwrap()).collect();
    assert!(titles.contains(&"WAIT [w]") && titles.contains(&"DONE [d]"), "{titles:?}");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    text = apply(&text, &edits);
    assert!(text.lines().nth(1).unwrap().starts_with("* WAIT [#A] Write report"), "{text}");

    // What a command has to say comes as a message.
    client.notifications.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.priority.down", "arguments": [context] }))
        .unwrap();
    client.settle();
    let said: Vec<&str> = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "window/showMessage")
        .filter_map(|notification| notification.params["message"].as_str())
        .collect();
    assert_eq!(said, ["Priority of current item set to B"]);

    // The agenda, from a code action, is a file shown to the editor; on its
    // lines the actions move it through time too.
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.list", "arguments": [context] }))
        .unwrap();
    client.settle();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    let agenda = shown.params["uri"].as_str().unwrap().to_string();
    assert!(agenda.ends_with("Agenda.org-agenda"), "{agenda}");
    let agenda_text = std::fs::read_to_string(agenda.trim_start_matches("file://")).unwrap();
    client.open(&agenda, &agenda_text);
    // The agenda's commands come through the command port, whose script is
    // at a place the keys can name, not code actions. Its file is not
    // read-only: Zed refuses a rename there, which answers what they ask.
    let agenda_path = std::path::PathBuf::from(agenda.trim_start_matches("file://"));
    assert!(!std::fs::metadata(&agenda_path).unwrap().permissions().readonly());
    // Rewritten in place: Zed follows a file outside the project by the
    // file itself, and loses one that another is renamed over.
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&agenda_path).unwrap());
    assert!(kinds(&mut client, &agenda, 0, json!(["org"])).is_empty());
    // The script ends with the port's address and token, then the
    // command's own arguments.
    let sent_to = |script: &std::path::Path| {
        let text = std::fs::read_to_string(script).unwrap();
        let words: Vec<String> = text.lines().last().unwrap().split_whitespace().map(str::to_string).collect();
        // The token is in the script's environment, off the command line.
        assert_eq!(words[words.len() - 2], "-");
        let token = text.split_whitespace().find_map(|word| word.strip_prefix("ORG_LSP_TOKEN=")).unwrap();
        // The address quoted, as a path is (on Unix, the socket's).
        (words[words.len() - 3].trim_matches('\'').to_string(), token.to_string())
    };
    let (address, token) = sent_to(&script_path);
    // On Unix, a socket beside the script, which only the user may use.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let socket = std::fs::metadata(&address).unwrap();
        assert!(socket.file_type().is_socket(), "{address}");
        assert_eq!(socket.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::path::Path::new(&address).parent(), script_path.parent());
    }
    // The agenda's file is in a place of its own beside the script, the
    // same one each time, for Zed to open again when it starts.
    assert!(agenda_path.starts_with(script_path.parent().unwrap().join("agenda")), "{}", agenda_path.display());
    // Without a row, a command acts where the cursor was last seen: here
    // on the entry, which `org.agenda.goto` shows.
    let row = agenda_text.lines().position(|line| line.contains("Write report")).unwrap();
    let highlights = client
        .request(
            "textDocument/documentHighlight",
            json!({ "textDocument": { "uri": agenda }, "position": { "line": row, "character": 3 } }),
        )
        .unwrap();
    assert_eq!(highlights, Value::Null);
    client.received.clear();
    org_lsp::port::send(&[address.clone(), token.clone(), "org.agenda.goto".into()]).unwrap();
    let mut shown = None;
    for _ in 0..2000 {
        client.settle();
        shown = client.received.iter().find(|request| request.method == "window/showDocument").cloned();
        if shown.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(shown.expect("the entry shown").params["uri"], WORK_URI);
    // In an Org file, with the row, the column and the file a task passes:
    // the server applies what the command does there, as Zed does nothing
    // with a command's result; `key:` runs what Org's key does there.
    let port_requests = |client: &mut Client, method: &str| {
        for _ in 0..2000 {
            client.settle();
            if let Some(found) = client.received.iter().find(|request| request.method == method) {
                return Some(found.clone());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    };
    client.received.clear();
    let in_work = |command: &str| -> Vec<String> {
        [&address, &token, command, "2", "3", "/org/work.org"].into_iter().map(str::to_string).collect()
    };
    org_lsp::port::send(&in_work("org.priority.up")).unwrap();
    let edit = port_requests(&mut client, "workspace/applyEdit").expect("the edit applied");
    let (file, edits) = edits_of(&edit);
    assert_eq!(file, WORK_URI);
    assert!(edits.iter().all(|edit| edit["range"]["start"]["line"] == 1), "{edits:?}");
    // Without a file, `key:` and `file:` act where the cursor was last
    // seen in an Org file, which Zed says by asking for highlights.
    client
        .request(
            "textDocument/documentHighlight",
            json!({ "textDocument": { "uri": WORK_URI }, "position": { "line": 1, "character": 2 } }),
        )
        .unwrap();
    client.received.clear();
    org_lsp::port::send(&[address.clone(), token.clone(), "key:C-c C-n".into()]).unwrap();
    let moved = port_requests(&mut client, "window/showDocument").expect("the cursor moved");
    assert_eq!(moved.params["uri"], WORK_URI);
    assert!(moved.params["selection"]["start"]["line"].as_u64().unwrap() > 1, "{:?}", moved.params);
    // What is asked with buttons is applied once answered: `org-goto`
    // moves to the heading picked.
    client.choice = None;
    client.received.clear();
    org_lsp::port::send(&in_work("org.goto")).unwrap();
    let asked = port_requests(&mut client, "window/showMessageRequest").expect("asked");
    let last = asked.params["actions"].as_array().unwrap().last().unwrap()["title"].as_str().unwrap().to_string();
    assert!(last.starts_with("Meeting"), "{last}");
    client.choice = Some(last);
    client.received.clear();
    org_lsp::port::send(&in_work("org.goto")).unwrap();
    let moved = port_requests(&mut client, "window/showDocument").expect("the cursor moved");
    assert_eq!(moved.params["uri"], WORK_URI);
    assert_eq!(moved.params["selection"]["start"]["line"], 5, "{:?}", moved.params);
    client.choice = None;
    client.received.clear();
    org_lsp::port::send(&[address.clone(), token, "org.agenda.later".into(), "1".into(), "1".into()]).unwrap();
    // The port's command comes on a channel of its own: wait for it.
    let mut later = agenda_text.clone();
    for _ in 0..2000 {
        client.settle();
        later = std::fs::read_to_string(&agenda_path).unwrap();
        if later != agenda_text {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_ne!(later, agenda_text);
    assert!(later.starts_with("Week-agenda (W22):"), "{later}");
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&agenda_path).unwrap()), inode);
    assert!(!std::fs::metadata(&agenda_path).unwrap().permissions().readonly());

    // A question that wants typed text is answered with a rename: its new
    // name is the date, and the command goes on with it.
    client.notifications.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.deadline", "arguments": [context] })).unwrap();
    client.settle();
    assert!(client.notifications.iter().any(|notification| notification.method == "window/showMessage"
        && notification.params["message"] == "Deadline: answer with a rename at the cursor"));
    let place = json!({ "textDocument": { "uri": WORK_URI }, "position": { "line": 1, "character": 4 } });
    let prepared = client.request("textDocument/prepareRename", place.clone()).unwrap();
    assert_eq!(prepared["placeholder"], "");
    client.received.clear();
    let mut rename = place.clone();
    rename["newName"] = json!("2026-05-25");
    assert_eq!(client.request("textDocument/rename", rename.clone()).unwrap(), json!({}));
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert!(apply(&text, &edits).contains("DEADLINE: <2026-05-25 Mon>"), "{edits:?}");
    // Answered, the question is gone: a rename is a rename again.
    assert_eq!(client.request("textDocument/prepareRename", place.clone()).unwrap()["placeholder"], "Write report");
    // `-` alone is the empty answer, for a client that sends no empty new
    // name (Zed): the prompt's default.
    let mut answered = Vec::new();
    for answer in ["", "-"] {
        client
            .request("workspace/executeCommand", json!({ "command": "org.deadline", "arguments": [context] }))
            .unwrap();
        client.settle();
        client.received.clear();
        rename["newName"] = json!(answer);
        client.request("textDocument/rename", rename.clone()).unwrap();
        client.settle();
        let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
        answered.push(apply(&text, &edits_of(edit).1));
    }
    assert!(answered[0].contains("DEADLINE: <"), "{}", answered[0]);
    assert_eq!(answered[0], answered[1]);

    // The keys that insert a heading are actions too, which the server
    // applies, the cursor then moved to the new heading.
    let offered = kinds(&mut client, WORK_URI, 3, json!(["org"]));
    assert!(offered.iter().any(|kind| kind == "org.insert.heading.after"), "{offered:?}");
    client.open(WORK_URI, WORK);
    client.received.clear();
    let applied =
        json!({ "textDocument": { "uri": WORK_URI }, "position": { "line": 1, "character": 3 }, "apply": true });
    client
        .request("workspace/executeCommand", json!({ "command": "org.insert.heading.after", "arguments": [applied] }))
        .unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    let inserted = apply(WORK, &edits);
    assert_eq!(inserted.lines().nth(3), Some("* "), "{inserted}");
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("moved");
    assert_eq!(shown.params["selection"]["start"], json!({ "line": 3, "character": 2 }));
    client.shutdown();
    // The script stays, to start a server when none runs, and so does the
    // agenda's file, which Zed opens again as it starts.
    assert!(script_path.exists() && agenda_path.exists());
    let stale = std::fs::read_to_string(&agenda_path).unwrap();

    // The next server takes the script over, nothing answering there, and
    // the agenda's file opened again is its agenda: rebuilt, and moved by
    // the port's commands.
    let mut client = Client::start(capabilities, options, None);
    // It opens its port once it has answered `initialize`.
    let mut taken = sent_to(&script_path);
    for _ in 0..2000 {
        if taken.0 != address {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        taken = sent_to(&script_path);
    }
    let (new_address, token) = taken;
    assert_ne!(new_address, address);
    client.open(&agenda, &stale);
    client.settle();
    let rebuilt = std::fs::read_to_string(&agenda_path).unwrap();
    assert!(rebuilt.starts_with("Week-agenda (W21):"), "{rebuilt}");
    // Zed reads the file again.
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": agenda, "version": 2 }, "contentChanges": [{ "text": rebuilt }] }),
    );
    let port_wait = |client: &mut Client, before: &str| {
        for _ in 0..2000 {
            client.settle();
            let now = std::fs::read_to_string(&agenda_path).unwrap_or_default();
            // Empty while the server writes it.
            if !now.is_empty() && now != before {
                return now;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        before.to_string()
    };
    org_lsp::port::send(&[new_address.clone(), token.clone(), "org.agenda.later".into()]).unwrap();
    assert!(port_wait(&mut client, &rebuilt).starts_with("Week-agenda (W22):"));
    // Closed, the agenda is opened again by the port, which needs none
    // open for that.
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": agenda } }));
    client.received.clear();
    org_lsp::port::send(&[new_address, token, "org.agenda.todos".into()]).unwrap();
    let mut shown = None;
    for _ in 0..2000 {
        client.settle();
        shown = client.received.iter().find(|request| request.method == "window/showDocument").cloned();
        if shown.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(shown.expect("the TODO list shown").params["uri"], agenda);
    assert!(std::fs::read_to_string(&agenda_path).unwrap().starts_with("Global list of TODO items"));
    client.shutdown();
    std::fs::remove_dir_all(state).unwrap();
}

/// The shared configuration file's options apply, under the editor's, and
/// a problem with it is shown to the user.
#[test]
fn reads_the_shared_configuration_file() {
    let root = workspace("config-file");
    let config = root.join("config.toml");
    std::fs::write(&config, "org_todo_keywords = [\"TODO\", \"WAIT\", \"|\", \"DONE\"]\norg_tags_column = \"far\"\n")
        .unwrap();
    let mut client = Client::editor(json!({ "config_file": config.display().to_string() }), None);
    client.settle();
    let shown: Vec<&str> = client
        .notifications
        .iter()
        .filter(|notification| notification.method == "window/showMessage")
        .filter_map(|notification| notification.params["message"].as_str())
        .collect();
    assert_eq!(shown, ["org-lsp: the option `org_tags_column` is malformed and is ignored"]);
    // The file's keywords are the ones in use.
    let uri = format!("file://{}", root.join("a.org").display());
    client.open(&uri, "* TODO Call\n");
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } });
    client.request("workspace/executeCommand", json!({ "command": "org.todo.next", "arguments": [context] })).unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert_eq!(apply("* TODO Call\n", &edits), "* WAIT Call\n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// Org's default template captures into `defaultNotesFile`, `~/.notes`
/// unless set. The capture buffer is still an Org file by its name.
#[test]
fn the_capture_buffer_of_a_target_without_org_in_its_name_is_an_org_file() {
    let root = workspace("capture-notes");
    let notes = root.join(".notes");
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    let mut client = Client::editor(options, None);
    let at = json!({ "textDocument": { "uri": format!("file://{}", root.join("a.org").display()) }, "position": { "line": 0, "character": 0 } });
    let mut context = at.clone();
    context["input"] = json!("t");
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] })).unwrap();
    client.settle();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    assert!(buffer.ends_with("/CAPTURE-.notes.org"), "{buffer}");
    let path = buffer.strip_prefix("file://").unwrap();
    client.open(&buffer, &std::fs::read_to_string(path).unwrap());
    let done = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.capture.finish", "arguments": [{ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } }] }),
    );
    assert_eq!(done, Ok(json!({ "close": buffer })));
    client.settle();
    // The target did not exist: the server wrote it, under its own name.
    assert!(std::fs::read_to_string(&notes).unwrap().starts_with("* Tasks\n** TODO "));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A template without a target captures to the end of `defaultNotesFile`.
#[test]
fn a_template_without_a_target_captures_into_the_default_notes_file() {
    let root = workspace("capture-no-target");
    let notes = root.join("notes.org");
    std::fs::write(&notes, "* Old\n").unwrap();
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] =
        json!([{ "key": "n", "description": "Note", "template": "* Quick note", "immediate_finish": true }]);
    let mut client = Client::editor(options, None);
    let at = json!({ "textDocument": { "uri": format!("file://{}", notes.display()) }, "position": { "line": 0, "character": 0 }, "input": "n" });
    let done = client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [at] }));
    assert_eq!(done, Ok(Value::Null));
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (file, edits) = edits_of(edit);
    assert_eq!(file, format!("file://{}", notes.display()));
    assert_eq!(apply("* Old\n", &edits), "* Old\n* Quick note\n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `%(sexp)` evaluated by Emacs, `%[file]` read relative to the file
/// captured from, `%c` the clipboard the editor sends.
#[test]
fn captures_with_lisp_files_and_the_clipboard() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("captures_with_lisp_files_and_the_clipboard: no Emacs, skipped");
        return;
    }
    let root = workspace("capture-lisp");
    let notes = root.join("notes.org");
    std::fs::write(&notes, "* Old\n").unwrap();
    std::fs::write(root.join("snippet.txt"), "from a file").unwrap();
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] = json!([{
        "key": "n",
        "description": "Note",
        "template": "* %(upcase \"abc\") %(concat \"%c\" \"!\") %[snippet.txt]",
        "immediate_finish": true,
    }]);
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let at = json!({
        "textDocument": { "uri": format!("file://{}", notes.display()) },
        "position": { "line": 0, "character": 0 },
        "input": "n",
        "clipboard": "a \"kill\"",
    });
    let done = client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [at] }));
    assert_eq!(done, Ok(Value::Null));
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert_eq!(apply("* Old\n", &edits), "* Old\n* ABC a \"kill\"! from a file\n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A link abbreviation that calls a function (`%(…)`): Emacs expands it,
/// when the function is marked safe; else Org's warning says why not.
#[test]
fn follows_links_whose_abbreviation_calls_a_function() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("follows_links_whose_abbreviation_calls_a_function: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    let mut config = "(defun my-up (tag) (upcase tag)) (put 'my-up 'org-link-abbrev-safe t) \
                      (defun my-raw (tag) tag)"
        .to_string();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config = format!("(add-to-list 'load-path {dir:?}) {config}");
    }
    options["emacs_config"] = json!(config);
    let mut client = Client::editor(options, None);
    let uri = "file:///org/links.org";
    client.open(
        uri,
        "#+LINK: up https://example.org/%(my-up)\n#+LINK: raw https://example.org/%(my-raw)\n[[up:hello]] [[raw:x]]\n",
    );
    let open = |client: &mut Client, character: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 2, "character": character } });
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
        client.settle();
        result
    };
    assert_eq!(open(&mut client, 3), Ok(Value::Null));
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["uri"], "https://example.org/HELLO");
    let refused = open(&mut client, 16).unwrap_err();
    assert!(refused.contains("Disabling unsafe link abbrev"), "{refused}");
    client.shutdown();
}

/// `org-capture-templates-contexts` and
/// `org-agenda-custom-commands-contexts`: the menus offer what holds where
/// they are asked for, a key standing for another one's template or
/// command there.
#[test]
fn offers_templates_and_commands_by_context() {
    let mut options = clock();
    options["org_capture_templates"] = json!([
        { "key": "t", "description": "Task", "template": "* TODO %?" },
        { "key": "w", "description": "Work task", "template": "* TODO %?" },
        { "key": "j", "description": "Journal", "template": "* %?" },
    ]);
    options["org_capture_templates_contexts"] = json!([
        { "key": "w", "contexts": [{ "in_file": "work" }] },
        { "key": "j", "use": "t", "contexts": [{ "not_in_mode": "agenda" }] },
    ]);
    options["org_agenda_custom_commands"] = json!([
        { "key": "h", "description": "Home", "type": "todo" },
        { "key": "o", "description": "Office", "type": "alltodo" },
    ]);
    options["org_agenda_custom_commands_contexts"] = json!([{ "key": "o", "contexts": [{ "in_buffer": "^work" }] }]);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", "* A\n");
    client.open("file:///org/home.org", "* B\n");
    let menu = |client: &mut Client, command: &str, uri: &str| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } });
        let asked =
            client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        asked["input"]["choices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|choice| format!("{}:{}", choice["key"].as_str().unwrap(), choice["label"].as_str().unwrap()))
            .collect::<Vec<_>>()
    };
    // `j` stands for `t` in files: `t` is not offered under its own key.
    assert_eq!(menu(&mut client, "org.capture", "file:///org/work.org"), ["w:Work task", "j:Task"]);
    assert_eq!(menu(&mut client, "org.capture", "file:///org/home.org"), ["j:Task"]);
    client.command("org.agenda.list", "file:///org/home.org", 0);
    client.view_text(VIEW);
    assert_eq!(menu(&mut client, "org.capture", VIEW), ["t:Task"]);
    let commands =
        |choices: Vec<String>| choices.into_iter().filter(|choice| choice.starts_with(['h', 'o'])).collect::<Vec<_>>();
    assert_eq!(commands(menu(&mut client, "org.agenda.dispatch", "file:///org/work.org")), ["h:Home", "o:Office"]);
    assert_eq!(commands(menu(&mut client, "org.agenda.dispatch", "file:///org/home.org")), ["h:Home"]);
    client.shutdown();
}

/// `org-capture-use-agenda-date`: capturing from the agenda takes the day
/// of the line the cursor is on, at midnight, as Emacs does; a template
/// with `:time-prompt` does not ask for it.
#[test]
fn captures_with_the_date_of_the_agenda_line() {
    let root = workspace("capture-agenda-date");
    let notes = root.join("notes.org");
    std::fs::write(&notes, "").unwrap();
    let diary = root.join("diary.org");
    std::fs::write(&diary, "").unwrap();
    let work = root.join("work.org");
    let text = "* TODO Write\nSCHEDULED: <2026-05-20 Wed>\n";
    std::fs::write(&work, text).unwrap();
    let mut options = clock();
    options["org_agenda_files"] = json!([work.display().to_string()]);
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_use_agenda_date"] = json!(true);
    options["org_capture_templates"] = json!([
        { "key": "n", "description": "Note", "template": "* Note %t %U" },
        { "key": "d", "description": "Day", "target": ["file+olp+datetree", diary.display().to_string()],
          "template": "* Day %t", "time_prompt": true },
    ]);
    let mut client = Client::editor(options, None);
    let uri = format!("file://{}", work.display());
    client.open(&uri, text);
    client.command("org.agenda.list", &uri, 0);
    let view = client.view_text(VIEW);
    let line = |needle: &str| view.lines().position(|line| line.contains(needle)).unwrap() as u32;
    let capture = |client: &mut Client, key: &str, line: u32| {
        let context = json!({
            "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 }, "keys": "", "input": key,
        });
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] }));
        assert_eq!(result, Ok(Value::Null));
        client.settle();
        let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("buffer");
        let buffer = show.params["uri"].as_str().unwrap().strip_prefix("file://").unwrap().to_string();
        let captured = std::fs::read_to_string(&buffer).unwrap();
        // Filed, to see where.
        let buffer = format!("file://{buffer}");
        client.open(&buffer, &captured);
        let context = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
        client.received.clear();
        client
            .request("workspace/executeCommand", json!({ "command": "org.capture.finish", "arguments": [context] }))
            .unwrap();
        client.settle();
        captured
    };
    assert_eq!(capture(&mut client, "n", line("Write")), "* Note <2026-05-20 Wed> [2026-05-20 Wed 00:00]\n");
    assert_eq!(capture(&mut client, "n", line("Thursday")), "* Note <2026-05-21 Thu> [2026-05-21 Thu 00:00]\n");
    let captured = capture(&mut client, "d", line("Write"));
    assert_eq!(captured, "**** Day <2026-05-20 Wed>\n");
    // The empty diary, not open, is written.
    let filed = std::fs::read_to_string(&diary).ok();
    // Under the day of the line; an empty file starts with a blank line,
    // as Emacs leaves it (tests/capture/cases.json).
    let tree = "\n* 2026\n** 2026-05 May\n*** 2026-05-20 Wednesday\n**** Day <2026-05-20 Wed>\n";
    assert_eq!(filed.as_deref(), Some(tree));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// Capturing from where there is no document (no file open): the
/// template and the answers come without a cursor.
#[test]
fn captures_from_no_document() {
    let root = workspace("capture-no-document");
    let notes = root.join("notes.org");
    std::fs::write(&notes, "* Old\n").unwrap();
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] = json!([{ "key": "n", "description": "Note", "template": "* %^{Title} %?" }]);
    let mut client = Client::editor(options, None);
    let run = |client: &mut Client, arguments: Value| {
        client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": arguments }))
    };
    let asked = run(&mut client, json!([])).unwrap();
    assert_eq!(asked["input"]["choices"], json!([{ "key": "n", "label": "Note" }]));
    let asked = run(&mut client, json!([{ "keys": "", "input": "n" }])).unwrap();
    assert_eq!(asked["input"]["prompt"], "Title");
    let mut context = asked["input"]["context"].clone();
    context["input"] = json!("Groceries");
    client.received.clear();
    assert_eq!(run(&mut client, json!([context])), Ok(Value::Null));
    client.settle();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    let buffer = show.params["uri"].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap(), "* Groceries \n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `org.capture.finish` with the buffer's text: a client may tell the
/// server of the last changes only after the command (coc.nvim waits),
/// and the text it sends is what gets filed. Text sent from another
/// buffer is not taken for the capture buffer's.
#[test]
fn files_the_capture_buffer_text_the_command_comes_with() {
    let root = workspace("capture-text");
    let notes = root.join("notes.org");
    std::fs::write(&notes, "* Old\n").unwrap();
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] = json!([{ "key": "n", "description": "Note", "template": "* %?" }]);
    let mut client = Client::editor(options, None);
    let notes_uri = format!("file://{}", notes.display());
    client.open(&notes_uri, "* Old\n");
    let at = json!({ "textDocument": { "uri": notes_uri }, "position": { "line": 0, "character": 0 }, "input": "n" });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [at] })).unwrap();
    client.settle();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    let shown = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    client.open(&buffer, &shown);
    let finish = |client: &mut Client, uri: &str, text: &str| {
        client.received.clear();
        let context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "text": text });
        client.request("workspace/executeCommand", json!({ "command": "org.capture.finish", "arguments": [context] }))
    };
    // No change of the buffer has reached the server; the text has it.
    finish(&mut client, &buffer, "* Call mom\n").unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert_eq!(apply("* Old\n", &edits), "* Old\n* Call mom\n");

    // From another buffer, its text is not the capture's.
    let at = json!({ "textDocument": { "uri": notes_uri }, "position": { "line": 0, "character": 0 }, "input": "n" });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [at] })).unwrap();
    client.settle();
    finish(&mut client, &notes_uri, "* Not this\n").unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert!(!apply("* Old\n", &edits).contains("Not this"));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `org-capture`: a template picked by its keys, a question answered, the
/// capture buffer shown as a file of its own, and its text put under the
/// target headline when the capture finishes.
#[test]
fn captures_into_a_file() {
    let root = workspace("capture");
    let notes = root.join("notes.org");
    std::fs::write(&notes, "* Tasks\n** TODO Old\n\n* Ideas\n").unwrap();
    let mut options = clock();
    options["org_capture_templates"] = json!([
        { "key": "t", "description": "Task", "target": ["file+headline", notes.display().to_string(), "Tasks"], "template": "* TODO %?\n%U" },
        { "key": "m", "description": "Meetings" },
        { "key": "mx", "description": "Meeting", "target": ["file", "notes.org"], "template": ["* With %^{Who} %?"] }
    ]);
    options["org_directory"] = json!(root.display().to_string());
    let mut client = Client::editor(options, None);
    let run = |client: &mut Client, command: &str, context: Value| {
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
    };
    let at = json!({ "textDocument": { "uri": format!("file://{}", notes.display()) }, "position": { "line": 0, "character": 0 } });

    let asked = run(&mut client, "org.capture", at.clone()).unwrap();
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(
        asked["input"]["choices"],
        json!([{ "key": "t", "label": "Task" }, { "key": "m", "label": "Meetings..." }])
    );
    let mut context = at.clone();
    context["keys"] = asked["input"]["context"]["keys"].clone();
    context["input"] = json!("m");
    let asked = run(&mut client, "org.capture", context.clone()).unwrap();
    assert_eq!(asked["input"]["choices"], json!([{ "key": "x", "label": "Meeting" }]));
    context["keys"] = json!("m");
    context["input"] = json!("x");
    let asked = run(&mut client, "org.capture", context.clone()).unwrap();
    assert_eq!((asked["input"]["kind"].as_str(), asked["input"]["prompt"].as_str()), (Some("text"), Some("Who")));
    for (key, value) in asked["input"]["context"].as_object().unwrap() {
        context[key] = value.clone();
    }
    context["input"] = json!("Bob");
    client.received.clear();
    assert_eq!(run(&mut client, "org.capture", context).unwrap(), Value::Null);
    client.settle();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    assert!(buffer.ends_with("/CAPTURE-notes.org"), "{buffer}");
    assert_eq!(show.params["selection"]["start"], json!({ "line": 0, "character": 11 }));
    let path = buffer.strip_prefix("file://").unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "* With Bob \n");

    // The editor opens the buffer and the user types; finishing puts it
    // at the end of the file.
    client.open(&buffer, "* With Bob \n");
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": buffer, "version": 2 }, "contentChanges": [{ "text": "* With Bob about lunch\n" }] }),
    );
    client.received.clear();
    let done = run(
        &mut client,
        "org.capture.finish",
        json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } }),
    );
    assert_eq!(done, Ok(json!({ "close": buffer })));
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (file, edits) = edits_of(edit);
    assert_eq!(file, format!("file://{}", notes.display()));
    // A blank line before it, as before "Ideas" (`org-blank-before-new-entry`).
    assert_eq!(
        apply("* Tasks\n** TODO Old\n\n* Ideas\n", &edits),
        "* Tasks\n** TODO Old\n\n* Ideas\n\n* With Bob about lunch\n"
    );

    // A second capture, aborted: nothing changes.
    let mut context = at.clone();
    context["input"] = json!("t");
    client.received.clear();
    run(&mut client, "org.capture", context).unwrap();
    client.settle();
    let buffer =
        client.received.iter().find(|request| request.method == "window/showDocument").unwrap().params["uri"].clone();
    assert_eq!(
        std::fs::read_to_string(buffer.as_str().unwrap().strip_prefix("file://").unwrap()).unwrap(),
        "** TODO \n[2026-05-18 Mon 10:30]"
    );
    client.received.clear();
    let aborted = run(
        &mut client,
        "org.capture.abort",
        json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } }),
    );
    assert_eq!(
        aborted,
        Ok(json!({ "close": buffer, "message": "Capture process aborted and target buffer cleaned up" }))
    );
    client.settle();
    assert!(client.received.iter().all(|request| request.method != "workspace/applyEdit"));

    // Refiled from the capture buffer: the entry goes under a refile target
    // of its file instead (`org-capture-refile`).
    let mut context = at.clone();
    context["input"] = json!("t");
    client.received.clear();
    run(&mut client, "org.capture", context).unwrap();
    client.settle();
    let buffer =
        client.received.iter().find(|request| request.method == "window/showDocument").unwrap().params["uri"].clone();
    let in_buffer = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
    let asked = run(&mut client, "org.capture.refile", in_buffer.clone()).unwrap();
    // A headline with only a keyword has no title.
    assert_eq!(asked["input"]["prompt"], "Refile subtree \"\" to");
    let names: Vec<&str> =
        asked["input"]["choices"].as_array().unwrap().iter().map(|choice| choice["key"].as_str().unwrap()).collect();
    assert_eq!(names, ["Tasks", "Ideas"]);
    let mut answer = in_buffer.clone();
    answer["input"] = json!("Ideas");
    client.received.clear();
    let refiled = run(&mut client, "org.capture.refile", answer).unwrap();
    assert_eq!(refiled["close"], buffer);
    let said = format!("Refile to \"Ideas\" in file {}: done", notes.display());
    assert_eq!(refiled["message"], said);
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(edit);
    assert_eq!(
        apply("* Tasks\n** TODO Old\n\n* Ideas\n", &edits),
        // Placed under "Tasks" first, which took the blank line, as in Emacs.
        "* Tasks\n** TODO Old\n* Ideas\n** TODO \n[2026-05-18 Mon 10:30]\n"
    );
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A link's search `::/regexp/` is `org-occur` in the link's file: a sparse
/// tree of the matches, as Emacs says.
#[test]
fn follows_a_regexp_search_as_a_sparse_tree() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/occur.org";
    client.open(uri, "* A\nfoo here\n* B\nbar\n** C\nfood\n[[file:occur.org::/fo+/]] [[file:other.org::/x/]]\n");
    let open = |client: &mut Client, character: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": character } });
        client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }))
    };
    let shown = open(&mut client, 3).unwrap();
    assert_eq!(shown["sparse"]["lines"], json!([1, 5, 6]));
    assert_eq!(shown["sparse"]["highlights"].as_array().unwrap().len(), 3, "{shown}");
    assert_eq!(shown["message"], "3 match(es) for regexp fo+");
    client.open("file:///org/other.org", "x\n");
    let refused = open(&mut client, 33);
    assert_eq!(refused, Err("A search by regular expression is followed only in the file the link is in".to_string()));
    client.shutdown();
}

/// `org-open-at-point` (`org.open`): an internal link moves the cursor in
/// its file, a URL goes to the system, a `file:` link and an `id:` link
/// open the other file at their place, a timestamp opens the agenda of its
/// day, the links of an entry are offered by key; go to definition answers
/// for links too, and on an agenda line the links of its entry open.
#[test]
fn opens_links() {
    let root = std::env::temp_dir().join(format!("org-lsp-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let notes = "* Notes\n* Two\n:PROPERTIES:\n:ID: two-id\n:END:\n";
    std::fs::write(root.join("notes.org"), notes).unwrap();
    let text = "* TODO Read [[https://orgmode.org][the manual]]\nSCHEDULED: <2026-05-19 Tue>\n\
                See [[*Target]], [[file:notes.org::*Two]] and [[id:two-id]].\n* Target\n";
    std::fs::write(root.join("work.org"), text).unwrap();
    let root_uri = format!("file://{}", root.display());
    let work = format!("{root_uri}/work.org");
    let mut client = Client::editor(clock(), Some(&root_uri));
    client.open(&work, text);
    let open = |client: &mut Client, line: u32, character: u32, input: Option<&str>| {
        client.received.clear();
        let mut context =
            json!({ "textDocument": { "uri": work }, "position": { "line": line, "character": character } });
        if let Some(input) = input {
            context["input"] = json!(input);
        }
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
        client.settle();
        let shown = client
            .received
            .iter()
            .find(|request| request.method == "window/showDocument")
            .map(|request| request.params.clone());
        (result, shown)
    };
    // `[[*Target]]`: the headline, in the same file.
    let (_, shown) = open(&mut client, 2, 6, None);
    let shown = shown.unwrap();
    assert_eq!(shown["uri"], work);
    assert_eq!(shown["selection"]["start"], json!({ "line": 3, "character": 0 }));
    // `[[file:notes.org::*Two]]` and `[[id:two-id]]`: the other file.
    for character in [20, 47] {
        let (_, shown) = open(&mut client, 2, character, None);
        let shown = shown.unwrap();
        assert_eq!(shown["uri"], format!("{root_uri}/notes.org"));
        assert_eq!(shown["selection"]["start"], json!({ "line": 1, "character": 0 }));
    }
    // A URL is for the system.
    let (_, shown) = open(&mut client, 0, 20, None);
    let shown = shown.unwrap();
    assert_eq!(shown["uri"], "https://orgmode.org");
    assert_eq!(shown["external"], true);
    // A timestamp: the agenda of its day.
    let (_, shown) = open(&mut client, 1, 14, None);
    assert_eq!(shown.unwrap()["uri"], VIEW);
    assert!(client.view_text(VIEW).starts_with("Day-agenda (W21):\nTuesday    19 May 2026\n"));
    // The links of the entry, offered by key, and the one picked opened.
    let (result, _) = open(&mut client, 0, 2, None);
    let input = &result.unwrap()["input"];
    assert_eq!(input["kind"], "key");
    let labels: Vec<&str> =
        input["choices"].as_array().unwrap().iter().map(|choice| choice["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["the manual (https://orgmode.org)", "*Target", "file:notes.org::*Two", "id:two-id"]);
    let (_, shown) = open(&mut client, 0, 2, Some("2"));
    assert_eq!(shown.unwrap()["selection"]["start"], json!({ "line": 3, "character": 0 }));
    // Go to definition on a link.
    let found = client
        .request(
            "textDocument/definition",
            json!({ "textDocument": { "uri": work }, "position": { "line": 2, "character": 6 } }),
        )
        .unwrap();
    assert_eq!(found["range"]["start"], json!({ "line": 3, "character": 0 }));
    // On an agenda line (`org-agenda-open-link`): the links of its entry.
    client.command("org.agenda.list", VIEW, 0);
    let agenda = client.view_text(VIEW);
    let line = agenda.lines().position(|line| line.contains("Read the manual")).unwrap() as u32;
    let result = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.open", "arguments": [{ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } }] }),
    );
    assert_eq!(result.unwrap()["input"]["choices"].as_array().unwrap().len(), 4);
    // On a planning line, but not on its timestamp: nothing to open.
    let refused = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.open", "arguments": [{ "textDocument": { "uri": work }, "position": { "line": 1, "character": 3 } }] }),
    );
    assert_eq!(refused.unwrap_err(), "No link found");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `org-add-note` (`org.add.note`): asks for the note, then writes it at
/// the start of the entry's log, headed `Note taken on`; from an agenda
/// line too (`org-agenda-add-note`).
#[test]
fn adds_a_note() {
    const URI: &str = "file:///org/work.org";
    let mut text = WORK.to_string();
    let mut client = Client::editor(clock(), None);
    client.open(URI, &text);
    let at = json!({ "textDocument": { "uri": URI }, "position": { "line": 1, "character": 0 } });
    let asked =
        client.request("workspace/executeCommand", json!({ "command": "org.add.note", "arguments": [at] })).unwrap();
    assert_eq!(asked["input"]["kind"], "note");
    assert_eq!(asked["input"]["prompt"], "Note for this entry");
    let requests =
        client.edit("org.add.note", URI, (1, 0), json!({ "input": "Asked for the numbers", "state": "" }), &mut text);
    assert!(requests.iter().any(|request| request.method == "workspace/applyEdit"));
    assert!(
        text.starts_with(
            "#+CATEGORY: work\n* TODO [#A] Write report :office:\nSCHEDULED: <2026-05-18 Mon 09:00>\n\
             - Note taken on [2026-05-18 Mon 10:30] \\\\\n  Asked for the numbers\n"
        ),
        "{text}"
    );
    // Before the first headline there is no entry.
    let refused = client.request(
        "workspace/executeCommand",
        json!({ "command": "org.add.note", "arguments": [{ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } }] }),
    );
    assert_eq!(refused.unwrap_err(), "Before first headline");
    // From the agenda, the line's entry.
    client.command("org.agenda.list", VIEW, 0);
    let agenda = client.view_text(VIEW);
    let line = agenda.lines().position(|line| line.contains("Call")).unwrap() as u32;
    let requests =
        client.edit("org.add.note", VIEW, (line, 0), json!({ "input": "From the agenda", "state": "" }), &mut text);
    assert!(requests.iter().any(|request| request.method == "workspace/applyEdit"));
    assert!(
        text.contains("DEADLINE: <2026-05-20 Wed>\n- Note taken on [2026-05-18 Mon 10:30] \\\\\n  From the agenda\n"),
        "{text}"
    );
    client.shutdown();
}

/// `org-add-note` in an editor with note buffers: the note is written
/// there, stored when finished, and not at all when cancelled.
#[test]
fn adds_a_note_from_a_note_buffer() {
    let mut client = Client::with_date_prompt(clock());
    let open = |client: &mut Client, file: &str| {
        client.open(file, "* Call\n");
        client.received.clear();
        let context = json!({ "textDocument": { "uri": file }, "position": { "line": 0, "character": 2 } });
        client
            .request("workspace/executeCommand", json!({ "command": "org.add.note", "arguments": [context] }))
            .unwrap();
        client.settle();
        let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
        let buffer = show.params["uri"].as_str().unwrap().to_string();
        let text = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
        assert_eq!(text, "# Insert note for this entry.\n\n\n");
        buffer
    };
    let finish = |client: &mut Client, command: &str, buffer: &str| {
        client.received.clear();
        let context = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
        let result =
            client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        assert_eq!(result["close"], buffer);
        client.settle();
        client
            .received
            .iter()
            .find(|request| request.method == "workspace/applyEdit")
            .map(|edit| apply("* Call\n", &edits_of(edit).1))
    };
    let buffer = open(&mut client, "file:///org/a.org");
    client.open(&buffer, "# Insert note for this entry.\n\nRang twice\n");
    assert_eq!(
        finish(&mut client, "org.capture.finish", &buffer).unwrap(),
        // As Emacs leaves it: the note at the end of the file, without a
        // newline after it.
        "* Call\n- Note taken on [2026-05-18 Mon 10:30] \\\\\n  Rang twice"
    );
    let buffer = open(&mut client, "file:///org/b.org");
    assert_eq!(finish(&mut client, "org.capture.abort", &buffer), None);
    client.shutdown();
}

/// `useTagInheritance` and `usePropertyInheritance` reach the outlines of
/// open documents and of files read from disk alike.
#[test]
fn inheritance_options_apply_to_open_and_read_files() {
    let root = workspace("inheritance");
    let text = "* Projects :work:\n:PROPERTIES:\n:OWNER: alice\n:END:\n** TODO Child\n";
    std::fs::write(root.join("disk.org"), text).unwrap();
    let mut options = clock();
    options["org_agenda_files"] = json!([root.display().to_string()]);
    options["org_use_tag_inheritance"] = json!(false);
    options["org_use_property_inheritance"] = json!(["OWNER"]);
    let mut client = Client::editor(options, None);
    let open = format!("file://{}/open.org", root.display());
    std::fs::write(root.join("open.org"), "").unwrap();
    client.open(&open, &text.replace("Child", "Open child"));
    let tags_view = |client: &mut Client, matching: &str| {
        let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 },
            "keys": "m", "ask": "match", "input": matching });
        client
            .request("workspace/executeCommand", json!({ "command": "org.agenda.dispatch", "arguments": [context] }))
            .unwrap();
        client.settle();
        client.view_text(VIEW)
    };
    // The children do not get `work`, but do get OWNER.
    let text = tags_view(&mut client, "work");
    assert_eq!(text.matches("Projects").count(), 2, "{text}");
    assert!(!text.contains("Child") && !text.contains("child"), "{text}");
    let text = tags_view(&mut client, "OWNER=\"alice\"");
    assert!(text.contains("TODO Child") && text.contains("TODO Open child"), "{text}");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// Table formulas: `org.table.recalculate` applies the `#+TBLFM:` line to
/// every line, `org.table.recalculate.line` to the cursor's line,
/// `org.table.iterate` until the table is stable, and `C-c C-c` on the
/// `#+TBLFM:` line applies that line's formulas.
#[test]
fn recalculates_tables() {
    const URI: &str = "file:///org/table.org";
    let mut client = Client::editor(json!({}), None);
    let start = "| a | b | c |\n|---+---+---|\n| 1 | 2 |   |\n| 3 | 4 |   |\n#+TBLFM: $3=$1*$2\n#+TBLFM: $3=$1+$2\n";
    client.open(URI, start);
    let mut version = 1;
    let mut run = |client: &mut Client, text: &mut String, command: &str, line: u32| {
        client.received.clear();
        let at = json!({ "textDocument": { "uri": URI }, "position": { "line": line, "character": 2 } });
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [at] }));
        client.settle();
        if let Some(edit) = client.received.iter().find(|request| request.method == "workspace/applyEdit") {
            let (_, edits) = edits_of(edit);
            *text = apply(text, &edits);
            version += 1;
            client.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": URI, "version": version }, "contentChanges": [{ "text": text }] }),
            );
            client.settle();
        }
        result
    };
    let mut text = start.to_string();
    run(&mut client, &mut text, "org.table.recalculate.line", 3).unwrap();
    assert_eq!(
        text,
        "| a | b |  c |\n|---+---+----|\n| 1 | 2 |    |\n| 3 | 4 | 12 |\n#+TBLFM: $3=$1*$2\n#+TBLFM: $3=$1+$2\n"
    );
    run(&mut client, &mut text, "org.table.recalculate", 0).unwrap();
    assert_eq!(
        text,
        "| a | b |  c |\n|---+---+----|\n| 1 | 2 |  2 |\n| 3 | 4 | 12 |\n#+TBLFM: $3=$1*$2\n#+TBLFM: $3=$1+$2\n"
    );
    // The second formula line, with the key of `C-c C-c`.
    run(&mut client, &mut text, "org.checkbox.toggle", 5).unwrap();
    assert_eq!(
        text,
        "| a | b | c |\n|---+---+---|\n| 1 | 2 | 3 |\n| 3 | 4 | 7 |\n#+TBLFM: $3=$1*$2\n#+TBLFM: $3=$1+$2\n"
    );
    let result = run(&mut client, &mut text, "org.table.iterate", 2).unwrap();
    assert_eq!(result["message"], "Convergence after 2 iterations");
    assert_eq!(
        text,
        "| a | b |  c |\n|---+---+----|\n| 1 | 2 |  2 |\n| 3 | 4 | 12 |\n#+TBLFM: $3=$1*$2\n#+TBLFM: $3=$1+$2\n"
    );
    let result = run(&mut client, &mut text, "org.table.iterate", 2).unwrap();
    assert_eq!(result["message"], "Table was already stable");
    // Errors as Emacs gives them; outside a table, the command does not
    // apply.
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": 100 }, "contentChanges": [{ "text": "text\n| 1 |  |\n#+TBLFM: $2=@-3\n" }] }),
    );
    client.settle();
    let error = client
        .request("workspace/executeCommand", json!({ "command": "org.table.recalculate", "arguments": [{ "textDocument": { "uri": URI }, "position": { "line": 1, "character": 1 } }] }))
        .unwrap_err();
    assert_eq!(error, "Row descriptor -3 leads outside table");
    // Off the table (`C-c *` turns the line into a heading there, in
    // Emacs), iterating refuses.
    let refused = client
        .request_raw("workspace/executeCommand", json!({ "command": "org.table.iterate", "arguments": [{ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 1 } }] }))
        .unwrap_err();
    assert_eq!(refused.message, "Not at a table");
    client.shutdown();
}

/// `org_agenda_tags_column` `"auto"` (the default): tags end at the right edge
/// of the window the editor says the agenda has (`org-lsp/agendaWidth`),
/// at column 80 until it says; a column of the user's stays.
#[test]
fn aligns_tags_to_the_window() {
    let tags_end = |text: &str| {
        let line = text.lines().find(|line| line.contains("Write report")).unwrap().to_string();
        assert!(line.ends_with(":office:"), "{line}");
        line.chars().count()
    };
    let mut client = Client::editor(clock(), None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", VIEW, 0);
    let text = client.show_view();
    assert_eq!(tags_end(&text), 80);
    client.notify("org-lsp/agendaWidth", json!({ "width": 100 }));
    client.settle();
    assert_eq!(tags_end(&client.refetch_view()), 100);
    client.notify("org-lsp/agendaWidth", json!({ "width": 90 }));
    client.settle();
    assert_eq!(tags_end(&client.refetch_view()), 90);
    client.shutdown();

    let mut options = clock();
    options["org_agenda_tags_column"] = json!(-70);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.list", VIEW, 0);
    client.show_view();
    client.notify("org-lsp/agendaWidth", json!({ "width": 100 }));
    client.settle();
    assert_eq!(tags_end(&client.refetch_view()), 70);
    client.shutdown();
}

/// A hover over an agenda line shows its entry: the headline and its text,
/// drawers folded, as Org in Markdown. Other lines, and Org files, have
/// none.
#[test]
fn hover_shows_the_entry() {
    let mut client = Client::editor(clock(), None);
    let work = "\
#+CATEGORY: work
* TODO [#A] Write report                                            :office:
SCHEDULED: <2026-05-18 Mon 09:00>
:PROPERTIES:
:ID: 1
:END:
Draft the summary.
** Sub
* Next
";
    client.open("file:///org/work.org", work);
    client.command("org.agenda.list", "file:///org/work.org", 0);
    client.show_view();
    let hover = |client: &mut Client, uri: &str, line: u32| {
        client
            .request(
                "textDocument/hover",
                json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 2 } }),
            )
            .unwrap()
    };
    let shown = hover(&mut client, VIEW, 3);
    assert_eq!(shown["contents"]["kind"], "markdown");
    assert_eq!(
        shown["contents"]["value"],
        "```org\n* TODO [#A] Write report :office:\nSCHEDULED: <2026-05-18 Mon 09:00>\n:PROPERTIES:...\nDraft the summary.\n```"
    );
    assert_eq!(hover(&mut client, VIEW, 1), Value::Null);
    assert_eq!(hover(&mut client, "file:///org/work.org", 1), Value::Null);
    // `org-lsp/preview`: the same text with its semantic tokens, for an
    // editor that shows it in a popup of its own. The first token is the
    // headline's stars.
    let preview = client
        .request(
            "org-lsp/preview",
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 3, "character": 2 } }),
        )
        .unwrap();
    assert_eq!(
        preview["text"],
        "* TODO [#A] Write report :office:\nSCHEDULED: <2026-05-18 Mon 09:00>\n:PROPERTIES:...\nDraft the summary."
    );
    let data = preview["data"].as_array().unwrap();
    let legend = &client.initialize["capabilities"]["semanticTokensProvider"]["legend"];
    assert_eq!((data[0].as_u64(), data[1].as_u64(), data[2].as_u64()), (Some(0), Some(0), Some(1)));
    assert_eq!(legend["tokenTypes"][data[3].as_u64().unwrap() as usize], "stars");
    let none = client
        .request(
            "org-lsp/preview",
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 1, "character": 0 } }),
        )
        .unwrap();
    assert_eq!(none, Value::Null);
    // An entry shown in a popup of the editor's own (`org-preview:`) is no
    // file of an agenda built from the open files.
    client.open_as("org-preview:/1", "org", "* TODO Shown in a popup\nSCHEDULED: <2026-05-18 Mon>\n");
    let (_, text) = client.view_command("org.agenda.redo", 0);
    assert!(!text.contains("Shown in a popup"), "{text}");
    client.shutdown();
}

/// `org.tags.set` (`C-c C-q`): with keys in `#+TAGS:`, a key at a time,
/// each turning its tag on or off, exclusive groups kept, until RET; in
/// the agenda for the line's entry, typed when no tag has a key.
#[test]
fn sets_tags_by_key_and_from_the_agenda() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/tags.org";
    let mut text = "#+TAGS: work(w) { @office(o) @home(h) }\n* TODO Task :old:\n".to_string();
    client.open(uri, &text);
    let ask = |client: &mut Client, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client
            .request("workspace/executeCommand", json!({ "command": "org.tags.set", "arguments": [context] }))
            .unwrap()
    };
    let asked = ask(&mut client, json!({}));
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(asked["input"]["prompt"], "Tags :old:");
    assert_eq!(asked["input"]["choices"][0], json!({ "key": "w", "label": "work" }));
    let answers = asked["input"]["context"]["answers"].clone();
    let asked = ask(&mut client, json!({ "input": "w", "answers": answers }));
    assert_eq!(asked["input"]["prompt"], "Tags :work:old:");
    assert_eq!(asked["input"]["choices"][0]["label"], "work (on)");
    let asked = ask(&mut client, json!({ "input": "o", "answers": asked["input"]["context"]["answers"] }));
    // `@home` takes the place of `@office` in their group.
    let asked = ask(&mut client, json!({ "input": "h", "answers": asked["input"]["context"]["answers"] }));
    assert_eq!(asked["input"]["prompt"], "Tags :work:@home:old:");
    let answers = asked["input"]["context"]["answers"].clone();
    client.edit("org.tags.set", uri, (1, 0), json!({ "input": "\r", "answers": answers }), &mut text);
    assert_eq!(
        text,
        format!("#+TAGS: work(w) {{ @office(o) @home(h) }}\n* TODO Task{}:work:@home:old:\n", " ".repeat(50))
    );

    // In the agenda: no tag has a key, so they are typed.
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.todos", VIEW, 0);
    let line = client.view_text(VIEW).lines().position(|line| line.contains("Call the client")).unwrap();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    let asked = client
        .request("workspace/executeCommand", json!({ "command": "org.tags.set", "arguments": [context] }))
        .unwrap();
    assert_eq!(asked["input"]["kind"], "text");
    assert_eq!(asked["input"]["prompt"], "Tags");
    assert_eq!(asked["input"]["value"], "");
    // Each tag completed, after the last `:` too.
    assert_eq!(asked["input"]["separator"], ":");
    let completions = asked["input"]["completions"].as_array().unwrap();
    assert!(completions.contains(&json!("office")), "{completions:?}");
    let mut context = context;
    context["input"] = json!("call:phone");
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.tags.set", "arguments": [context] })).unwrap();
    client.settle();
    let requests = std::mem::take(&mut client.received);
    let request = requests.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (file, edits) = edits_of(request);
    assert_eq!(file, "file:///org/work.org");
    assert!(apply(WORK, &edits).contains(":call:phone:\nDEADLINE"), "{}", apply(WORK, &edits));
    client.shutdown();
}

/// The tables of `org-table.el`: the meta keys move and delete columns
/// and rows there, `TAB` goes to the next field and makes a row past the
/// last, `C-c C-c` aligns, `C-c -` puts a rule under the row, sorting asks
/// for the type (and the column before the first one), a deleted row goes
/// to the register, and the `#+TBLFM:` line follows the columns.
#[test]
fn edits_tables() {
    let mut client = Client::editor(json!({}), None);
    let uri = "file:///org/table.org";
    let mut text = "| a | bb |\n| 3 | 1 |\n| 2 | 4 |\n#+TBLFM: $2=$1*2\n".to_string();
    client.open(uri, &text);
    let run = |client: &mut Client, command: &str, line: u32, character: u32, extra: Value| {
        let mut context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
    };
    // `M-<right>` on the first column: the columns swap, so do the formulas.
    let carried = run(&mut client, "org.meta.right", 0, 2, json!({})).unwrap();
    let edits = carried["edits"].as_array().unwrap().clone();
    text = apply(&text, &edits);
    assert_eq!(text, "| bb | a |\n|  1 | 3 |\n|  4 | 2 |\n#+TBLFM: $1=$2*2\n");
    assert_eq!(carried["cursor"], json!({ "line": 0, "character": 7 }));
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 2 }, "contentChanges": [{ "text": text }] }),
    );
    // `TAB` in the last field: a new row.
    let carried = run(&mut client, "org.table.next.field", 2, 8, json!({})).unwrap();
    let after = apply(&text, carried["edits"].as_array().unwrap());
    assert_eq!(after, "| bb | a |\n|  1 | 3 |\n|  4 | 2 |\n|    |   |\n#+TBLFM: $1=$2*2\n");
    assert_eq!(carried["cursor"], json!({ "line": 3, "character": 2 }));
    // Sorting asks for the type, then sorts by the cursor's column (the
    // first line too: no rule sets it apart).
    let asked = run(&mut client, "org.sort", 1, 8, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Sort Table");
    assert_eq!(asked["input"]["choices"][1], json!({ "key": "n", "label": "numeric" }));
    let carried = run(&mut client, "org.sort", 1, 8, json!({ "input": "N" })).unwrap();
    assert_eq!(
        apply(&text, carried["edits"].as_array().unwrap()),
        "|  1 | 3 |\n|  4 | 2 |\n| bb | a |\n#+TBLFM: $1=$2*2\n"
    );
    // Before the first column it asks which.
    let asked = run(&mut client, "org.sort", 1, 0, json!({})).unwrap();
    assert_eq!(asked["input"]["kind"], "text");
    assert_eq!(asked["input"]["context"], json!({ "step": "column" }));
    let asked = run(&mut client, "org.sort", 1, 0, json!({ "step": "column", "input": "1" })).unwrap();
    assert_eq!(asked["input"]["context"], json!({ "step": "type", "answers": "1" }));
    let carried = run(&mut client, "org.sort", 1, 0, json!({ "step": "type", "answers": "1", "input": "N" })).unwrap();
    assert_eq!(
        apply(&text, carried["edits"].as_array().unwrap()),
        "|  4 | 2 |\n|  1 | 3 |\n| bb | a |\n#+TBLFM: $1=$2*2\n"
    );
    // `M-S-<up>`: the row goes, to the register.
    let carried = run(&mut client, "org.shiftmeta.up", 1, 3, json!({})).unwrap();
    assert_eq!(carried["copy"], "|  1 | 3 |\n");
    assert_eq!(apply(&text, carried["edits"].as_array().unwrap()), "| bb | a |\n|  4 | 2 |\n#+TBLFM: $1=$2*2\n");
    // `C-c -` and `C-c C-c`.
    let carried = run(&mut client, "org.table.hline", 0, 2, json!({})).unwrap();
    assert_eq!(
        apply(&text, carried["edits"].as_array().unwrap()),
        "| bb | a |\n|----+---|\n|  1 | 3 |\n|  4 | 2 |\n#+TBLFM: $1=$2*2\n"
    );
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 3 }, "contentChanges": [{ "text": "|a|b|\n|1|22|\n" }] }),
    );
    let carried = run(&mut client, "org.checkbox.toggle", 1, 1, json!({})).unwrap();
    assert_eq!(apply("|a|b|\n|1|22|\n", carried["edits"].as_array().unwrap()), "| a |  b |\n| 1 | 22 |\n");
    // Code actions offer what the keys do there.
    let actions = client
        .request(
            "textDocument/codeAction",
            json!({ "textDocument": { "uri": uri }, "range": { "start": { "line": 1, "character": 1 }, "end": { "line": 1, "character": 1 } }, "context": { "diagnostics": [] } }),
        )
        .unwrap();
    let titles: Vec<&str> = actions.as_array().unwrap().iter().filter_map(|action| action["title"].as_str()).collect();
    assert!(titles.contains(&"Delete the table row"), "{titles:?}");
    // Not in a table: the table's own commands refuse (`C-c -`,
    // `org.table.hline`, turns the line into an item there, in Emacs).
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": 4 }, "contentChanges": [{ "text": "Text\n" }] }),
    );
    assert_eq!(run(&mut client, "org.table.blank.field", 0, 0, json!({})).unwrap_err(), "Not at a table");
    client.shutdown();
}

/// `org-cite-insert-processor`: none, one of Org's that cannot insert,
/// and one org-lsp does not have, refused with Org's messages.
#[test]
fn refuses_citation_processors_other_than_basic() {
    let uri = "file:///tmp/org-lsp-cite-processor/notes.org";
    for (processor, refused) in [
        (json!(false), "No processor set to insert citations"),
        (json!("csl"), "Processor csl cannot insert citations"),
        (json!("citar"), "Unknown processor citar"),
    ] {
        let mut client = Client::editor(json!({ "org_cite_insert_processor": processor }), None);
        client.open(uri, "See here.\n");
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 4 } });
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.cite.insert", "arguments": [context] }));
        assert_eq!(result, Err(refused.to_string()));
        client.shutdown();
    }
}

/// `org-cite-insert` (`C-c C-x @`): keys one at a time from the
/// bibliography until done, a style with the prefix argument; on a
/// citation a key added after the others; with the prefix argument on a
/// reference, that reference goes.
#[test]
fn inserts_and_deletes_citations() {
    let directory = std::env::temp_dir().join(format!("org-lsp-cite-insert-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("refs.bib"),
        "@book{knuth1984, author = {Knuth, Donald E.}, title = {The {\\TeX}book}, year = 1984}\n@misc{doe2020, title = {A Study}}\n",
    )
    .unwrap();
    let uri = format!("file://{}", directory.join("notes.org").display());
    let uri = uri.as_str();
    let mut text = "#+bibliography: refs.bib\n\nSee here.\n".to_string();
    let mut client = Client::editor(json!({}), None);
    client.open(uri, &text);
    let ask = |client: &mut Client, command: &str, position: (u32, u32), extra: Value| {
        let mut context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": position.0, "character": position.1 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
    };
    let asked = ask(&mut client, "org.cite.insert", (2, 4), json!({})).unwrap();
    assert_eq!(asked["input"]["kind"], "choice");
    assert_eq!(asked["input"]["prompt"], "Key (empty input exits)");
    assert_eq!(asked["input"]["context"], json!({ "step": "keys", "answers": "" }));
    let choices = asked["input"]["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 2, "no (done) before a key: {choices:?}");
    assert_eq!(choices[0]["key"], "knuth1984");
    assert_eq!(choices[0]["label"], "Knuth, Donald E.           1984  The {\\TeX}book");
    let asked =
        ask(&mut client, "org.cite.insert", (2, 4), json!({ "step": "keys", "answers": "", "input": "knuth1984" }))
            .unwrap();
    assert_eq!(asked["input"]["prompt"], "Key (empty input exits) knuth1984");
    assert_eq!(asked["input"]["choices"].as_array().unwrap().last().unwrap(), &json!({ "key": "", "label": "(done)" }));
    client.edit(
        "org.cite.insert",
        uri,
        (2, 4),
        json!({ "step": "keys", "answers": "knuth1984", "input": "" }),
        &mut text,
    );
    assert_eq!(text, "#+bibliography: refs.bib\n\nSee [cite:@knuth1984]here.\n");
    // On the citation's closing bracket: a key after the others.
    let asked = ask(&mut client, "org.cite.insert", (2, 20), json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Key");
    assert_eq!(asked["input"]["context"], json!({ "step": "key" }));
    client.edit("org.cite.insert", uri, (2, 20), json!({ "step": "key", "input": "doe2020" }), &mut text);
    assert_eq!(text, "#+bibliography: refs.bib\n\nSee [cite:@knuth1984;@doe2020]here.\n");
    // On the style: which one.
    let asked = ask(&mut client, "org.cite.insert", (2, 6), json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "Style (\"\" for default)");
    assert_eq!(asked["input"]["choices"][0], json!({ "key": "", "label": "(default)" }));
    client.edit("org.cite.insert", uri, (2, 6), json!({ "step": "style", "input": "text" }), &mut text);
    assert_eq!(text, "#+bibliography: refs.bib\n\nSee [cite/text:@knuth1984;@doe2020]here.\n");
    // `C-u`: the reference at the cursor goes.
    client.edit("org.cite.insert.prefix", uri, (2, 30), json!({}), &mut text);
    assert_eq!(text, "#+bibliography: refs.bib\n\nSee [cite/text:@knuth1984]here.\n");
    // Where no citation may go, and without a bibliography.
    let error = ask(&mut client, "org.cite.insert", (0, 3), json!({})).unwrap_err();
    assert_eq!(error, "Cannot insert a citation here");
    client.open("file:///org/plain.org", "Text\n");
    let error = client
        .request(
            "workspace/executeCommand",
            json!({ "command": "org.cite.insert", "arguments": [{
                "textDocument": { "uri": "file:///org/plain.org" }, "position": { "line": 0, "character": 0 },
            }] }),
        )
        .unwrap_err();
    assert_eq!(error, "No bibliography set");
    client.shutdown();
    std::fs::remove_dir_all(directory).unwrap();
}

/// `org_property_format`: a property set is written as the format says.
#[test]
fn writes_properties_with_org_property_format() {
    let mut options = clock();
    options["org_property_format"] = json!("%-6s| %s");
    let mut client = Client::editor(options, None);
    let uri = "file:///org/format.org";
    let mut text = "* Task\n".to_string();
    client.open(uri, &text);
    client.edit(
        "org.property.set",
        uri,
        (0, 0),
        json!({ "step": "value", "answers": "Color", "input": "red" }),
        &mut text,
    );
    assert_eq!(text, "* Task\n:PROPERTIES:\n:Color:| red\n:END:\n");
    client.shutdown();
}

/// `org-set-property` asks for a name, then a value: one of the allowed
/// ones when `NAME_ALL` says which; `S-<right>` goes to the next of them,
/// `C-c C-c` in the drawer asks what to do, and the effort is set from
/// the agenda.
#[test]
fn sets_and_deletes_properties() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/props.org";
    let mut text = "#+PROPERTY: Color_ALL red green\n* TODO Task\n".to_string();
    client.open(uri, &text);
    let ask = |client: &mut Client, command: &str, line: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap()
    };
    let asked = ask(&mut client, "org.property.set", 1, json!({}));
    assert_eq!(asked["input"]["kind"], "text");
    assert_eq!(asked["input"]["prompt"], "Property");
    assert_eq!(asked["input"]["context"], json!({ "step": "name" }));
    assert!(asked["input"]["completions"].as_array().unwrap().contains(&json!("Color")));
    let asked = ask(&mut client, "org.property.set", 1, json!({ "step": "name", "input": "Color" }));
    assert_eq!(asked["input"]["kind"], "choice");
    assert_eq!(asked["input"]["prompt"], "Color value");
    assert_eq!(
        asked["input"]["choices"],
        json!([{ "key": "red", "label": "red" }, { "key": "green", "label": "green" }])
    );
    assert_eq!(asked["input"]["context"], json!({ "step": "value", "answers": "Color" }));
    client.edit(
        "org.property.set",
        uri,
        (1, 0),
        json!({ "step": "value", "answers": "Color", "input": "red" }),
        &mut text,
    );
    assert_eq!(text, "#+PROPERTY: Color_ALL red green\n* TODO Task\n:PROPERTIES:\n:Color:    red\n:END:\n");
    // The name set last is the default next time.
    let asked = ask(&mut client, "org.property.set", 1, json!({}));
    assert_eq!(asked["input"]["prompt"], "Property [Color]");
    // `S-<right>` on the property's line.
    client.edit("org.shift.right", uri, (3, 2), json!({}), &mut text);
    assert!(text.contains(":Color:    green\n"), "{text}");
    // `C-c C-c` in the drawer: `d` deletes, and the drawer goes too.
    let asked = ask(&mut client, "org.checkbox.toggle", 3, json!({}));
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(asked["input"]["prompt"], "Property Action");
    let asked = ask(&mut client, "org.checkbox.toggle", 3, json!({ "step": "action", "input": "d" }));
    assert_eq!(
        asked["input"]["choices"],
        json!([{ "key": "CATEGORY", "label": "CATEGORY" }, { "key": "COLOR", "label": "COLOR" }])
    );
    client.edit("org.checkbox.toggle", uri, (3, 0), json!({ "step": "delete-name", "input": "COLOR" }), &mut text);
    assert_eq!(text, "#+PROPERTY: Color_ALL red green\n* TODO Task\n");
    // TODO through a property changes the keyword.
    client.edit(
        "org.property.set",
        uri,
        (1, 0),
        json!({ "step": "value", "answers": "TODO", "input": "DONE" }),
        &mut text,
    );
    assert!(text.starts_with("#+PROPERTY: Color_ALL red green\n* DONE Task"), "{text}");
    // SCHEDULED through a property schedules the entry, as `org-schedule`
    // does; an empty value takes the date out.
    client.edit(
        "org.property.set",
        uri,
        (1, 0),
        json!({ "step": "value", "answers": "SCHEDULED", "input": "2026-05-20" }),
        &mut text,
    );
    assert!(text.contains("\nSCHEDULED: <2026-05-20 Wed>\n"), "{text}");
    client.edit(
        "org.property.set",
        uri,
        (1, 0),
        json!({ "step": "value", "answers": "SCHEDULED", "input": "" }),
        &mut text,
    );
    assert!(!text.contains("SCHEDULED"), "{text}");
    let error = client
        .request(
            "workspace/executeCommand",
            json!({ "command": "org.property.set", "arguments": [{
            "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 },
            "step": "name", "input": "two words",
        }] }),
        )
        .unwrap_err();
    assert_eq!(error, "Invalid property name: \"two words\"");

    // The effort of an agenda line's entry, typed.
    client.open("file:///org/work.org", WORK);
    client.command("org.agenda.todos", VIEW, 0);
    let line = client.view_text(VIEW).lines().position(|line| line.contains("Call the client")).unwrap();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    let asked = client
        .request("workspace/executeCommand", json!({ "command": "org.effort.set", "arguments": [context] }))
        .unwrap();
    assert_eq!(asked["input"]["kind"], "text");
    assert_eq!(asked["input"]["prompt"], "Effort");
    let mut context = context;
    context["step"] = json!("effort-value");
    context["input"] = json!("1:30");
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.effort.set", "arguments": [context] })).unwrap();
    client.settle();
    let requests = std::mem::take(&mut client.received);
    let request = requests.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, edits) = edits_of(request);
    assert!(
        apply(WORK, &edits).contains("DEADLINE: <2026-05-20 Wed>\n:PROPERTIES:\n:Effort:   1:30\n:END:\n"),
        "{}",
        apply(WORK, &edits)
    );
    client.shutdown();
}

/// `org_agenda_text_search_extra_files`: the search view goes through
/// these files too, after the agenda files; the other views do not.
#[test]
fn searches_extra_files() {
    let directory = std::env::temp_dir().join(format!("org-lsp-extra-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let notes = directory.join("notes.org");
    std::fs::write(&notes, "* Note about the report\n* TODO Not a report task\n").unwrap();
    let mut options = clock();
    options["org_agenda_text_search_extra_files"] = json!([notes.display().to_string()]);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    let context = json!({ "textDocument": { "uri": "file:///org/work.org" }, "position": { "line": 0, "character": 0 },
        "keys": "s", "ask": "search", "input": "report" });
    client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.dispatch", "arguments": [context] }))
        .unwrap();
    client.settle();
    let text = client.view_text(VIEW);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Search words: report", "{text}");
    assert!(lines[1].contains("Write report"), "{text}");
    assert!(lines[2].contains("notes:") && lines[2].contains("Note about the report"), "{text}");
    assert!(lines[3].contains("TODO Not a report task"), "{text}");
    client.command("org.agenda.todos", VIEW, 0);
    assert!(!client.view_text(VIEW).contains("Not a report task"));
    client.shutdown();
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Clock tables: `C-c C-x C-r` inserts one for the subtree, `S-<right>` on
/// its `#+BEGIN:` line moves its block a day on, `C-c C-c` there fills it
/// in again, and `C-c C-x C-u` fills in one over the agenda files, the
/// other open file among them.
#[test]
fn writes_clock_tables() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/work.org";
    let mut text = "* Write\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 08:00]--[2026-05-18 Mon 09:15] =>  1:15\n:END:\n\
                    ** Draft\nCLOCK: [2026-05-17 Sun 09:30]--[2026-05-17 Sun 10:00] =>  0:30\n"
        .to_string();
    client.open(uri, &text);
    client.open("file:///org/home.org", "* Garden\nCLOCK: [2026-05-18 Mon 07:00]--[2026-05-18 Mon 07:20] =>  0:20\n");
    let run = |client: &mut Client, text: &mut String, command: &str, line: u32, count: Option<i64>| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });
        if let Some(count) = count {
            context["count"] = json!(count);
        }
        let carried =
            client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] })).unwrap();
        *text = apply(text, carried["edits"].as_array().unwrap());
        client.file_version += 1;
        client.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": *text }] }),
        );
        client.settle();
        carried["cursor"].clone()
    };
    let cursor = run(&mut client, &mut text, "org.clock.report", 0, None);
    assert_eq!(cursor, json!({ "line": 1, "character": 0 }));
    assert_eq!(
        text.lines().take(9).collect::<Vec<_>>(),
        [
            "* Write",
            "#+BEGIN: clocktable :scope subtree :maxlevel 2",
            "#+CAPTION: Clock summary at [2026-05-18 Mon 10:30]",
            "| Headline     | Time   |      |",
            "|--------------+--------+------|",
            "| *Total time* | *1:45* |      |",
            "|--------------+--------+------|",
            "| Write        | 1:45   |      |",
            "| \\_  Draft    |        | 0:30 |",
        ]
    );
    // A block, moved a day on and a day back: today's clocks.
    text = text.replacen(":scope subtree :maxlevel 2", ":scope subtree :maxlevel 2 :block yesterday", 1);
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    run(&mut client, &mut text, "org.shift.right", 1, None);
    assert!(
        text.contains(":block today\n#+CAPTION: Clock summary at [2026-05-18 Mon 10:30], for Monday, May 18, 2026.")
    );
    assert!(text.contains("| *Total time* | *1:15* |"), "{text}");
    // `C-c C-c` on the `#+END:` line.
    let end = text.lines().position(|line| line == "#+END:").unwrap() as u32;
    text = text.replacen(":block today", ":block yesterday", 1);
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    let cursor = run(&mut client, &mut text, "org.checkbox.toggle", end, None);
    assert!(text.contains("| *Total time* | *0:30* |"), "{text}");
    let end = text.lines().position(|line| line == "#+END:").unwrap() as u32;
    assert_eq!(cursor, json!({ "line": end, "character": 0 }));
    // Over the agenda files: the open files.
    text = text.replacen(":scope subtree :maxlevel 2 :block yesterday", ":scope agenda :maxlevel 1", 1);
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    run(&mut client, &mut text, "org.dblock.update", 3, None);
    let table: Vec<&str> = text.lines().skip(3).take(9).collect();
    assert_eq!(
        table,
        [
            "| File     | Headline         | Time   |",
            "|----------+------------------+--------|",
            "|          | ALL *Total time* | *2:05* |",
            "|----------+------------------+--------|",
            "| home.org | *File time*      | *0:20* |",
            "|          | Garden           | 0:20   |",
            "|----------+------------------+--------|",
            "| work.org | *File time*      | *1:45* |",
            "|          | Write            | 1:45   |",
        ]
    );
}

/// The clock history: `C-u C-c C-x C-i` offers the interrupted entry and
/// the recent ones, `C-c C-x C-x` clocks back into the last, `C-u C-u`
/// marks the default task and `C-u C-u C-u` starts when the last clock
/// stopped.
#[test]
fn clocks_in_from_the_history() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/work.org";
    let mut text = "* TODO Write :office:\n* Read\n* Call\n".to_string();
    client.open(uri, &text);
    let run = |client: &mut Client, text: &mut String, command: &str, line: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        for request in std::mem::take(&mut client.received) {
            if request.method == "workspace/applyEdit" {
                let (_, edits) = edits_of(&request);
                *text = apply(text, &edits);
                client.file_version += 1;
                client.notify(
                    "textDocument/didChange",
                    json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": *text }] }),
                );
                client.settle();
            }
        }
        result
    };
    // Nothing clocked yet.
    let error = run(&mut client, &mut text, "org.clock.in", 0, json!({ "count": 4 })).unwrap_err();
    assert!(format!("{error:?}").contains("No recent clock"), "{error:?}");
    let answer = run(&mut client, &mut text, "org.clock.in.last", 0, json!({})).unwrap();
    assert_eq!(answer["message"], "No last clock");
    run(&mut client, &mut text, "org.clock.in", 0, json!({})).unwrap();
    let read = text.lines().position(|line| line == "* Read").unwrap() as u32;
    run(&mut client, &mut text, "org.clock.in", read, json!({})).unwrap();
    let asked = run(&mut client, &mut text, "org.clock.in", 0, json!({ "count": 4 })).unwrap();
    assert_eq!(asked["input"]["prompt"], "Clock-in on task: ");
    assert_eq!(
        asked["input"]["choices"],
        json!([
            { "key": "i", "label": "work          TODO Write" },
            { "key": "c", "label": "work          Read" },
            { "key": "1", "label": "work          Read" },
            { "key": "2", "label": "work          TODO Write" },
        ])
    );
    // The interrupted entry, picked.
    run(&mut client, &mut text, "org.clock.in", 2, json!({ "count": 4, "input": "i" })).unwrap();
    assert_eq!(text.lines().nth(2).unwrap(), "CLOCK: [2026-05-18 Mon 10:30]", "{text}");
    let write_clock = text.lines().filter(|line| line.starts_with("CLOCK: [2026-05-18 Mon 10:30]")).count();
    assert_eq!(write_clock, 3, "{text}");
    run(&mut client, &mut text, "org.clock.out", 0, json!({})).unwrap();
    // Back into the last one.
    let answer = run(&mut client, &mut text, "org.clock.in.last", 2, json!({})).unwrap();
    assert_eq!(answer["message"], "Clocking back: Write (in work.org)");
    run(&mut client, &mut text, "org.clock.out", 0, json!({})).unwrap();
    // `C-u C-u`: the default task, offered as `d`.
    let call = text.lines().position(|line| line == "* Call").unwrap() as u32;
    run(&mut client, &mut text, "org.clock.in", call, json!({ "count": 16 })).unwrap();
    let asked = run(&mut client, &mut text, "org.clock.in", 0, json!({ "count": 4 })).unwrap();
    assert_eq!(asked["input"]["choices"][0], json!({ "key": "d", "label": "work          Call" }));
    let error = run(&mut client, &mut text, "org.clock.in", 0, json!({ "count": 4, "input": "z" })).unwrap_err();
    assert!(format!("{error:?}").contains("Invalid task choice z"), "{error:?}");
}

/// Runs `command` on `uri` at `line` with `extra` in its context, and
/// applies the edits the server sends to `text`.
fn run_applying(client: &mut Client, uri: &str, text: &mut String, command: &str, line: u32, extra: Value) -> Value {
    let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });
    for (key, value) in extra.as_object().into_iter().flatten() {
        context[key] = value.clone();
    }
    client.received.clear();
    let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
    client.settle();
    apply_received(client, uri, text);
    result.unwrap_or_else(|error| json!({ "error": error }))
}

/// Applies to `text` the edits the server sent for `uri`, as an editor
/// does, and tells the server.
fn apply_received(client: &mut Client, uri: &str, text: &mut String) {
    for request in std::mem::take(&mut client.received) {
        if request.method == "workspace/applyEdit" {
            // Only the file's edits: an ID a link made goes elsewhere.
            let (edited, edits) = edits_of(&request);
            if edited != uri {
                continue;
            }
            *text = apply(text, &edits);
            client.file_version += 1;
            client.notify(
                "textDocument/didChange",
                json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": *text }] }),
            );
            client.settle();
        }
    }
}

/// `org-resolve-clocks` and the resolution `org-clock-in` makes first
/// (`org-clock-auto-clock-resolution`), as Emacs asks and leaves the file:
/// `tests/clock/resolve.json` (`scripts/clock_resolve_reference.py`). Each
/// question is answered with the next answer Emacs was given.
#[test]
fn resolving_clocks_matches_emacs() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/clock/resolve.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut failures = String::new();
    for (index, case) in cases.iter().enumerate() {
        let (today, now) = case["clock"].as_str().unwrap().split_once(' ').unwrap();
        let mut options = case.get("options").cloned().unwrap_or_else(|| json!({}));
        options["clock"] = json!({ "today": today, "now": now });
        let mut client = Client::editor(options, None);
        const URI: &str = "file:///org/clock.org";
        let mut text = case["text"].as_str().unwrap().to_string();
        client.open(URI, &text);
        let mut answers: Vec<String> =
            case["answers"].as_array().unwrap().iter().map(|answer| answer.as_str().unwrap().to_string()).collect();
        answers.reverse();
        let (mut asked, mut said, mut failed) = (Vec::<String>::new(), String::new(), false);
        'steps: for step in case["steps"].as_array().unwrap() {
            let step: Vec<&str> = step.as_array().unwrap().iter().map(|part| part.as_str().unwrap()).collect();
            let (command, extra) = match step[0] {
                "resolve" if step.len() > 1 => ("org.clock.resolve", json!({ "count": 4 })),
                "resolve" => ("org.clock.resolve", json!({})),
                _ => {
                    let line = text.lines().position(|line| line.starts_with('*') && line.contains(step[1])).unwrap();
                    ("org.clock.in", json!({ "line": line }))
                }
            };
            let line = extra.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
            let mut extra = extra;
            extra.as_object_mut().unwrap().remove("line");
            loop {
                let result = run_applying(&mut client, URI, &mut text, command, line, extra.clone());
                if result.get("error").is_some() {
                    failed = true;
                    break 'steps;
                }
                if let Some(message) = result["message"].as_str().filter(|message| !message.is_empty()) {
                    said = message.to_string();
                }
                let Some(input) = result.get("input") else { break };
                let prompt = input["prompt"].as_str().unwrap().to_string();
                asked.push(prompt);
                let Some(answer) = answers.pop() else { break 'steps };
                let mut next = json!({ "input": answer });
                if let Some(count) = extra.get("count") {
                    next["count"] = count.clone();
                }
                for (key, value) in input["context"].as_object().into_iter().flatten() {
                    next[key] = value.clone();
                }
                extra = next;
            }
        }
        client.shutdown();
        let expected = case["expected"].as_str().unwrap();
        // The date prompt shows its default after the prompt in Emacs.
        let emacs_asked: Vec<String> = case["asked"]
            .as_array()
            .unwrap()
            .iter()
            .map(|prompt| {
                let prompt = prompt.as_str().unwrap();
                if prompt.starts_with("Date+time [") {
                    "Date+time".to_string()
                } else {
                    prompt.to_string()
                }
            })
            .collect();
        let same_text = if expected.starts_with("ERROR") { failed } else { !failed && text == expected };
        if !same_text || asked != emacs_asked || said != case["message"].as_str().unwrap() {
            failures.push_str(&format!(
                "\ncase {index}: {:?} {:?}\n--- emacs asked {emacs_asked:?}, said {}\n{expected}\n\
                 --- org-lsp asked {asked:?}, said {said:?}, failed {failed}\n{text}\n",
                case["steps"], case["answers"], case["message"]
            ));
        }
    }
    assert!(failures.is_empty(), "{failures}");
}

/// Clocking in from an agenda line resolves the open clocks first, as
/// `org-agenda-clock-in` clocks in through `org-clock-in`; with
/// `org-clock-resolve-expert`, the question is the prompt alone.
#[test]
fn resolves_clocks_before_clocking_in_from_the_agenda() {
    let uri = "file:///org/work.org";
    let mut options = clock();
    options["org_clock_resolve_expert"] = json!(true);
    let mut client = Client::editor(options, None);
    let mut text = "* TODO Write\n* TODO Call\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:00]\n:END:\n".to_string();
    client.open(uri, &text);
    client.command("org.agenda.todos", uri, 0);
    let view = client.view_text(VIEW);
    let line = view.lines().position(|line| line.ends_with("TODO Write")).expect("the entry") as u32;
    let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    let mut asked = Vec::new();
    for answer in ["K", "", ""] {
        client.received.clear();
        let result = client
            .request("workspace/executeCommand", json!({ "command": "org.clock.in", "arguments": [context.clone()] }))
            .unwrap();
        client.settle();
        apply_received(&mut client, uri, &mut text);
        let Some(input) = result.get("input") else { break };
        asked.push((input["prompt"].clone(), input["expert"].clone()));
        for (key, value) in input["context"].as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        context["input"] = json!(answer);
    }
    assert_eq!(
        asked,
        [
            (json!("Dangling clock started 30 mins ago [jkKtTgGSscCiq]? "), json!(true)),
            (json!("Keep how many minutes (default 30): "), Value::Null),
        ]
    );
    assert_eq!(
        text,
        "* TODO Write\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n:END:\n\
         * TODO Call\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:00]--[2026-05-18 Mon 10:30] =>  0:30\n:END:\n"
    );
    client.shutdown();
}

/// `org-clock-idle-time`: back after more than that, the editor is asked
/// what to do with the idle time.
#[test]
fn asks_about_idle_time() {
    let uri = "file:///org/work.org";
    let mut options = clock();
    options["org_clock_idle_time"] = json!(10);
    let mut client = Client::editor(options, None);
    let mut text = "* A\n".to_string();
    client.open(uri, &text);
    run_applying(&mut client, uri, &mut text, "org.clock.in", 0, json!({}));
    assert_eq!(text, "* A\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n:END:\n");
    // Five minutes are not idle time; forty are.
    client.notify("org-lsp/setClock", json!({ "today": "2026-05-18", "now": "10:35" }));
    client
        .request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } }),
        )
        .ok();
    client.settle();
    assert!(!client.received.iter().any(|request| request.method == "window/showMessageRequest"));
    client.notify("org-lsp/setClock", json!({ "today": "2026-05-18", "now": "11:15" }));
    client.choice = Some("Subtract the idle time from the current clock. [s]".to_string());
    client.received.clear();
    client
        .request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } }),
        )
        .ok();
    client.settle();
    let asked = client.received.iter().find(|request| request.method == "window/showMessageRequest").expect("asked");
    assert_eq!(asked.params["message"], "Clocked in & idle for 40.0 mins [jkKtTgGSscCiq]? ");
    apply_received(&mut client, uri, &mut text);
    assert_eq!(
        text,
        "* A\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 11:15]\nCLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:35] =>  0:05\n:END:\n"
    );
}

/// The capture types and targets past `entry` and `plain`: an item under a
/// headline, a date tree entry for a date asked first, a table line, the
/// clocked entry and an entry by its ID.
#[test]
fn captures_items_tables_date_trees_and_the_clock() {
    let root = workspace("capture-more");
    let notes = root.join("notes.org");
    let text = "* Shopping\n- milk\n* Table\n| a |\n|---|\n* Linked\n:PROPERTIES:\n:ID: abc-123\n:END:\n";
    std::fs::write(&notes, text).unwrap();
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] = json!([
        { "key": "i", "description": "Item", "type": "item", "target": ["file+headline", "", "Shopping"],
          "template": "%^{What}", "immediate_finish": true },
        { "key": "j", "description": "Journal", "target": ["file+olp+datetree", ""], "template": "* %^{Title} %U",
          "time_prompt": true, "immediate_finish": true },
        { "key": "t", "description": "Row", "type": "table-line", "target": ["file+headline", "", "Table"],
          "template": "| new |", "immediate_finish": true },
        { "key": "c", "description": "Clocked", "type": "item", "target": ["clock"], "immediate_finish": true },
        { "key": "d", "description": "By ID", "type": "plain", "target": ["id", "abc-123"],
          "template": "Note", "immediate_finish": true }
    ]);
    let uri = format!("file://{}", notes.display());
    let mut client = Client::editor(options, None);
    client.open(&uri, text);
    let mut current = text.to_string();
    let capture = |client: &mut Client, current: &mut String, key: &str, answers: &[&str]| {
        let mut context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "input": key });
        let mut asked = Vec::new();
        for answer in answers {
            let result = client
                .request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] }))
                .unwrap();
            asked.push(result["input"]["prompt"].as_str().unwrap_or("").to_string());
            context = result["input"]["context"].clone();
            context["input"] = json!(answer);
        }
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] }));
        client.settle();
        apply_received(client, &uri, current);
        (asked, result)
    };
    let (asked, _) = capture(&mut client, &mut current, "i", &["eggs"]);
    assert_eq!(asked, ["What"]);
    assert!(current.starts_with("* Shopping\n- milk\n- eggs\n* Table"), "{current}");
    let (asked, _) = capture(&mut client, &mut current, "j", &["2026-03-05", "Spring"]);
    assert_eq!(asked, ["Date for tree entry", "Title"]);
    assert!(
        current.ends_with("* 2026\n** 2026-03 March\n*** 2026-03-05 Thursday\n**** Spring [2026-03-05 Thu 00:00]\n"),
        "{current}"
    );
    let _ = capture(&mut client, &mut current, "t", &[]);
    assert!(current.contains("* Table\n| a   |\n|-----|\n| new |\n* Linked"), "{current}");
    // No clock runs: the clock target is refused.
    let (_, refused) = capture(&mut client, &mut current, "c", &[]);
    let refused = refused.unwrap_err();
    assert!(refused.contains("No running clock"), "{refused}");
    let _ = capture(&mut client, &mut current, "d", &[]);
    assert!(current.contains(":ID: abc-123\n:END:\nNote\n"), "{current}");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `:clock-in` with `:clock-resume`: the capture stops the clock, clocks
/// the captured entry, and starts the clock it stopped again;
/// `:clock-keep` leaves the captured entry clocked.
#[test]
fn captures_with_the_clock() {
    let uri = "file:///org/notes.org";
    let template = |keep: bool| {
        json!([{ "key": "m", "description": "Meeting", "target": ["file+headline", "/org/notes.org", "Inbox"],
                 "template": "* Meeting", "clock_in": true, "clock_resume": true, "clock_keep": keep,
                 "immediate_finish": true }])
    };
    for keep in [false, true] {
        let mut options = clock();
        options["org_capture_templates"] = template(keep);
        let mut client = Client::editor(options, None);
        let mut text = "* Work\n* Inbox\n".to_string();
        client.open(uri, &text);
        run_applying(&mut client, uri, &mut text, "org.clock.in", 0, json!({}));
        client.notify("org-lsp/setClock", json!({ "today": "2026-05-18", "now": "10:40" }));
        run_applying(&mut client, uri, &mut text, "org.capture", 0, json!({ "input": "m" }));
        let expected = if keep {
            "* Work\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:40] =>  0:10\n:END:\n\
             * Inbox\n** Meeting\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:40]\n:END:\n"
        } else {
            "* Work\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:40]\n\
             CLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:40] =>  0:10\n:END:\n\
             * Inbox\n** Meeting\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:40]--[2026-05-18 Mon 10:40] =>  0:00\n:END:\n"
        };
        assert_eq!(text, expected, "keep {keep}");
        client.shutdown();
    }
}

/// `%a` from an agenda line: a link to the line's entry.
#[test]
fn captures_a_link_to_the_agenda_entry() {
    let mut options = clock();
    options["org_capture_templates"] = json!([{ "key": "l", "description": "Link",
        "target": ["file+headline", "/org/home.org", "Inbox"], "template": "* About %a", "immediate_finish": true }]);
    let mut client = Client::editor(options, None);
    client.open("file:///org/work.org", WORK);
    let mut home = format!("{HOME}* Inbox\n");
    client.open("file:///org/home.org", &home);
    client.command("org.agenda.list", "file:///org/work.org", 0);
    client.view_text(VIEW);
    // From the line of `Write report`.
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 3, "character": 0 }, "input": "l" });
    client.received.clear();
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] })).unwrap();
    client.settle();
    apply_received(&mut client, "file:///org/home.org", &mut home);
    assert!(home.ends_with("* Inbox\n** About [[file:/org/work.org::*Write report][Write report]]\n"), "{home}");
}

/// `%:keyword`: the properties of the stored link. An `id:` link has
/// `:type`, `:link` and `:description`; `:annotation` is `%a`; others are
/// empty, as Emacs leaves them for a link to an Org file.
#[test]
fn captures_the_properties_of_the_link() {
    for use_id in [false, true] {
        let mut options = clock();
        options["org_id_link_to_org_use_id"] = json!(use_id);
        options["org_capture_templates"] = json!([{ "key": "l", "description": "Link",
            "target": ["file+headline", "/org/home.org", "Inbox"],
            "template": "* %:type|%:link|%:description|%:annotation|%:initial|%:foo|%:Type", "immediate_finish": true }]);
        let mut client = Client::editor(options, None);
        client.open("file:///org/work.org", WORK);
        let mut home = format!("{HOME}* Inbox\n");
        client.open("file:///org/home.org", &home);
        client.command("org.agenda.list", "file:///org/work.org", 0);
        client.view_text(VIEW);
        let context =
            json!({ "textDocument": { "uri": VIEW }, "position": { "line": 3, "character": 0 }, "input": "l" });
        client.received.clear();
        client
            .request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] }))
            .unwrap();
        client.settle();
        apply_received(&mut client, "file:///org/home.org", &mut home);
        let line = home.lines().last().unwrap();
        if use_id {
            let id = line.split('|').nth(1).unwrap().strip_prefix("id:").expect(line);
            assert_eq!(line, format!("** id|id:{id}|Write report|[[id:{id}][Write report]]|||"));
        } else {
            assert_eq!(line, "** |||[[file:/org/work.org::*Write report][Write report]]|||");
        }
        client.shutdown();
    }
}

/// `org-store-link` and `org-insert-link`: a link to a headline, stored,
/// then inserted with the description changed; with
/// `org_id_link_to_org_use_id` the entry gets an ID and the link uses it.
#[test]
fn stores_and_inserts_links() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/notes.org";
    let mut text = "* Tasks\n** Write report [1/2]\nbody\n* Links\n\n".to_string();
    client.open(uri, &text);
    run_applying(&mut client, uri, &mut text, "org.link.store", 2, json!({}));
    let asked = run_applying(&mut client, uri, &mut text, "org.link.insert", 4, json!({}));
    assert_eq!(asked["input"]["prompt"], "Insert link (default file:/org/notes.org::*Write report)", "{asked}");
    let context = asked["input"]["context"].clone();
    let asked = run_applying(
        &mut client,
        uri,
        &mut text,
        "org.link.insert",
        4,
        json!({ "input": "", "step": context["step"], "answers": context["answers"] }),
    );
    assert_eq!(asked["input"]["prompt"], "Description", "{asked}");
    assert_eq!(asked["input"]["value"], "Write report", "{asked}");
    let context = asked["input"]["context"].clone();
    run_applying(
        &mut client,
        uri,
        &mut text,
        "org.link.insert",
        4,
        json!({ "input": "The report", "step": context["step"], "answers": context["answers"] }),
    );
    assert_eq!(text, "* Tasks\n** Write report [1/2]\nbody\n* Links\n[[*Write report][The report]]\n");
    // Nothing is stored any more.
    run_applying(&mut client, uri, &mut text, "org.link.insert.last", 4, json!({}));
    assert!(text.ends_with("[[*Write report][The report]]\n"), "{text}");

    let mut options = clock();
    options["org_id_link_to_org_use_id"] = json!(true);
    let mut client = Client::editor(options, None);
    let mut text = "* Tasks\n".to_string();
    client.open(uri, &text);
    run_applying(&mut client, uri, &mut text, "org.link.store", 0, json!({}));
    let id = text.lines().find_map(|line| line.strip_prefix(":ID:")).map(str::trim).unwrap_or_default().to_string();
    assert_eq!(id.len(), 36, "{text}");
    run_applying(&mut client, uri, &mut text, "org.link.insert.last", 4, json!({}));
    assert!(text.ends_with(&format!(":END:\n[[id:{id}][Tasks]]\n")), "{text}");
    // `org-id-method` and `org-id-prefix`: the time, as `org-id-ts-format`
    // writes it, after `Org:`.
    let mut options = clock();
    options["org_id_method"] = json!("ts");
    options["org_id_prefix"] = json!("Org");
    let mut client = Client::editor(options.clone(), None);
    let mut text = "* Tasks\n".to_string();
    client.open(uri, &text);
    run_applying(&mut client, uri, &mut text, "org.id.create", 0, json!({}));
    let id = text.lines().find_map(|line| line.strip_prefix(":ID:")).map(str::trim).unwrap_or_default().to_string();
    assert!(id.starts_with("Org:20260518T1030") && id.len() == "Org:20260518T103000.000000".len(), "{id}");
}

/// `org-id-complete`: `id:` at the link prompt asks for an entry, of
/// this file or of a file with IDs, which gets an ID if it has none; the
/// description offered is its headline.
#[test]
fn completes_id_links_to_entries() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/notes.org";
    let other = "file:///org/other.org";
    let mut text = "* Here\nx\n".to_string();
    client.open(uri, &text);
    let other_text = "* Far\n:PROPERTIES:\n:ID: far-id\n:END:\n** Child\n";
    client.open(other, other_text);
    client.open("file:///org/plain.org", "* Plain\n");
    let answer = |client: &mut Client, text: &mut String, asked: &Value, input: &str| {
        let context = asked["input"]["context"].clone();
        let extra = json!({ "input": input, "step": context["step"], "answers": context["answers"] });
        run_applying(client, uri, text, "org.link.insert", 1, extra)
    };
    let asked = run_applying(&mut client, uri, &mut text, "org.link.insert", 1, json!({}));
    let asked = answer(&mut client, &mut text, &asked, "id:");
    assert_eq!(asked["input"]["prompt"], "Entry", "{asked}");
    assert_eq!(asked["input"]["completions"], json!(["Here/", "Far/ (other.org)", "Far/Child/ (other.org)"]));
    let asked = answer(&mut client, &mut text, &asked, "Far/Child/ (other.org)");
    assert_eq!(asked["input"]["prompt"], "Description", "{asked}");
    assert_eq!(asked["input"]["value"], "Child", "{asked}");
    // The entry in the other file gets its ID in the same edit.
    let context = asked["input"]["context"].clone();
    let arguments = json!([{ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 },
        "input": "Child", "step": context["step"], "answers": context["answers"] }]);
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.link.insert", "arguments": arguments }))
        .unwrap();
    client.settle();
    let request = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let changes = request.params["edit"]["documentChanges"].as_array().unwrap();
    let edited = |name: &str, before: &str| {
        let change = changes.iter().find(|change| change["textDocument"]["uri"] == name).expect(name);
        apply(before, change["edits"].as_array().unwrap())
    };
    let far = edited(other, other_text);
    let id = far.lines().filter_map(|line| line.strip_prefix(":ID:")).map(str::trim).nth(1).unwrap().to_string();
    assert_eq!(
        far,
        format!("* Far\n:PROPERTIES:\n:ID: far-id\n:END:\n** Child\n:PROPERTIES:\n:ID:       {id}\n:END:\n")
    );
    assert_eq!(edited(uri, &text), format!("* Here\n[[id:{id}][Child]]x\n"));
    client.received.clear();

    // An entry of this file: its ID goes in first, the link after it.
    let asked = run_applying(&mut client, uri, &mut text, "org.link.insert", 1, json!({}));
    let asked = answer(&mut client, &mut text, &asked, "id");
    let asked = answer(&mut client, &mut text, &asked, "Here");
    assert_eq!(asked["input"]["value"], "Here", "{asked}");
    answer(&mut client, &mut text, &asked, "");
    let id = text.lines().find_map(|line| line.strip_prefix(":ID:")).map(str::trim).unwrap().to_string();
    assert_eq!(text, format!("* Here\n:PROPERTIES:\n:ID:       {id}\n:END:\n[[id:{id}]]x\n"));
}

/// `org-id-find`: an ID is looked for in the link's file, then in the
/// files `org-id-locations-file` lists (names relative to it), the
/// agenda files and their archives; without `org-id-track-globally`
/// only in the link's file. `org-id-completion-targets` says what an
/// `id:` link completes to.
#[test]
fn looks_for_ids_where_the_id_options_say() {
    let root = std::env::temp_dir().join(format!("org-lsp-id-lookup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("far")).unwrap();
    std::fs::write(root.join("far/kept.org"), "* Kept\n:PROPERTIES:\n:ID: kept-id\n:END:\n").unwrap();
    std::fs::write(root.join(".org-id-locations"), "\n((\"far/kept.org\" \"kept-id\"))\n").unwrap();
    std::fs::write(root.join("agenda.org"), "* Top\n** Sub\n").unwrap();
    std::fs::write(root.join("agenda.org_archive"), "* Old\n:PROPERTIES:\n:ID: old-id\n:END:\n").unwrap();
    let uri = format!("file://{}/notes.org", root.display());
    let text = "* Here\n:PROPERTIES:\n:ID: here-id\n:END:\n[[id:kept-id]] [[id:old-id]] [[id:here-id]]\n";
    let open = |client: &mut Client, character: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 4, "character": character } });
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
        client.settle();
        result.map(|_| {
            let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
            shown.params["uri"].as_str().unwrap().rsplit('/').next().unwrap().to_string()
        })
    };
    let mut options = clock();
    options["org_agenda_files"] = json!([root.join("agenda.org").display().to_string()]);
    options["org_id_locations_file"] = json!(root.join(".org-id-locations").display().to_string());
    let mut client = Client::editor(options.clone(), None);
    client.open(&uri, text);
    assert_eq!(open(&mut client, 3).as_deref(), Ok("kept.org"));
    assert_eq!(open(&mut client, 20).as_deref(), Ok("agenda.org_archive"));
    // The IDs of the files are kept; an ID that moved to another file is
    // looked for again, and found there.
    let rewrite = |name: &str, text: &str| {
        std::fs::write(root.join(name), text).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(root.join(name)).unwrap().set_modified(later).unwrap();
    };
    rewrite("far/kept.org", "* Kept\n");
    rewrite("agenda.org", "* Top\n** Sub\n:PROPERTIES:\n:ID: kept-id\n:END:\n");
    assert_eq!(open(&mut client, 3).as_deref(), Ok("agenda.org"));
    rewrite("agenda.org", "* Top\n** Sub\n");
    assert_eq!(open(&mut client, 3), Err("Cannot find entry with ID \"kept-id\"".to_string()));
    client.shutdown();
    std::fs::write(root.join("far/kept.org"), "* Kept\n:PROPERTIES:\n:ID: kept-id\n:END:\n").unwrap();

    // `org-id-search-archives` off: not in the archives.
    options["org_id_search_archives"] = json!(false);
    let mut client = Client::editor(options.clone(), None);
    client.open(&uri, text);
    assert_eq!(open(&mut client, 20), Err("Cannot find entry with ID \"old-id\"".to_string()));
    client.shutdown();

    // `org-id-track-globally` off: only in this file.
    options["org_id_track_globally"] = json!(false);
    let mut client = Client::editor(options.clone(), None);
    client.open(&uri, text);
    assert_eq!(open(&mut client, 35).as_deref(), Ok("notes.org"));
    assert_eq!(
        open(&mut client, 3),
        Err("Please turn on `org-id-track-globally' if you want to track IDs".to_string())
    );
    client.shutdown();

    // `org-id-completion-targets`: the agenda files' top headlines, by
    // the file's name first as the first targets are not this file.
    options["org_id_track_globally"] = json!(true);
    options["org_id_completion_targets"] = json!([{ "files": "agenda", "level": 1 }]);
    let mut client = Client::editor(options, None);
    let mut text = text.to_string();
    client.open(&uri, &text);
    let asked = run_applying(&mut client, &uri, &mut text, "org.link.insert", 5, json!({}));
    let context = asked["input"]["context"].clone();
    let extra = json!({ "input": "id:", "step": context["step"], "answers": context["answers"] });
    let asked = run_applying(&mut client, &uri, &mut text, "org.link.insert", 5, extra);
    assert_eq!(asked["input"]["completions"], json!(["agenda.org/", "agenda.org/Top/"]), "{asked}");
    client.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

/// `org-link-search-must-match-exact-headline`: following a link to a
/// headline that is not there asks whether to make it (`query-to-create`),
/// at the end of the file, and shows it; no is Emacs's error. With the
/// option off, the words are looked for in the text.
#[test]
fn offers_to_make_a_missing_headline() {
    let uri = "file:///org/make.org";
    let text = "See [[Missing one]].\n* A\nmissing  one here\n";
    let open = |client: &mut Client, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 8 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.open", "arguments": [context] }));
        client.settle();
        result
    };
    let mut client = Client::editor(clock(), None);
    client.open(uri, text);
    let asked = open(&mut client, json!({})).unwrap();
    assert_eq!(asked["input"]["prompt"], "No match - create this as a new heading? ", "{asked}");
    let context = asked["input"]["context"].clone();
    let refused = open(&mut client, json!({ "input": "n", "step": context["step"], "answers": context["answers"] }));
    assert_eq!(refused, Err("No match for fuzzy expression: Missing one".to_string()));
    let mut edited = text.to_string();
    open(&mut client, json!({ "input": "y", "step": context["step"], "answers": context["answers"] })).unwrap();
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["selection"]["start"], json!({ "line": 3, "character": 0 }));
    apply_received(&mut client, uri, &mut edited);
    assert_eq!(edited, format!("{text}* Missing one\n"));
    client.shutdown();

    let mut options = clock();
    options["org_link_search_must_match_exact_headline"] = json!(false);
    let mut client = Client::editor(options, None);
    client.open(uri, text);
    assert_eq!(open(&mut client, json!({})), Ok(Value::Null));
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["selection"]["start"], json!({ "line": 2, "character": 0 }));
    client.shutdown();
}

/// `org-return-follows-link`: RET on a link follows it and types nothing;
/// a question following asks goes by `window/showMessageRequest`. Off,
/// RET breaks the line.
#[test]
fn return_follows_links_when_asked() {
    let uri = "file:///org/ret.org";
    let text = "See [[*Target]] and [[Nowhere]] x\n* Target\n";
    let ret = |client: &mut Client, character: u32| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": character } });
        client.received.clear();
        let result =
            client.request("workspace/executeCommand", json!({ "command": "org.return", "arguments": [context] }));
        client.settle();
        result.unwrap()
    };
    let mut options = clock();
    options["org_return_follows_link"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open(uri, text);
    assert_eq!(ret(&mut client, 6)["edits"], json!([]));
    let shown = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
    assert_eq!(shown.params["selection"]["start"], json!({ "line": 1, "character": 0 }));
    assert_eq!(ret(&mut client, 22)["edits"], json!([]));
    let asked = client.received.iter().find(|request| request.method == "window/showMessageRequest").expect("asked");
    assert_eq!(asked.params["message"], "No match - create this as a new heading? ");
    // After the link, a new line.
    assert_ne!(ret(&mut client, 33)["edits"], json!([]));
    client.shutdown();

    let mut client = Client::editor(clock(), None);
    client.open(uri, text);
    assert_ne!(ret(&mut client, 6)["edits"], json!([]));
    assert!(!client.received.iter().any(|request| request.method == "window/showDocument"));
    client.shutdown();
}

/// `textDocument/documentLink`: URLs and files at once, places in files
/// once resolved, as the file and the line; hover over a link shows it as
/// Emacs does, and the entry it leads to.
#[test]
fn links_are_document_links_with_hover() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/a.org";
    let text = "* Target\n:PROPERTIES:\n:ID: abc\n:END:\nBody\n* Links\n[[*Target][go]] https://orgmode.org [[id:abc]] [[file:b.org]] [[file:b.org::*B head]]\n";
    client.open(uri, text);
    client.open("file:///org/b.org", "* B head\nIn b.\n");
    let links = client.request("textDocument/documentLink", json!({ "textDocument": { "uri": uri } })).unwrap();
    let links = links.as_array().unwrap();
    let targets: Vec<Value> = links.iter().map(|link| link["target"].clone()).collect();
    assert_eq!(
        targets,
        vec![Value::Null, json!("https://orgmode.org"), Value::Null, json!("file:///org/b.org"), Value::Null],
        "{links:?}"
    );
    assert_eq!(links[0]["tooltip"], "LINK: *Target");
    assert_eq!(
        links[0]["range"],
        json!({ "start": { "line": 6, "character": 0 }, "end": { "line": 6, "character": 15 } })
    );
    let resolved = |client: &mut Client, link: &Value| client.request("documentLink/resolve", link.clone()).unwrap();
    assert_eq!(resolved(&mut client, &links[0])["target"], "file:///org/a.org#L1,1");
    assert_eq!(resolved(&mut client, &links[2])["target"], "file:///org/a.org#L1,1");
    assert_eq!(resolved(&mut client, &links[4])["target"], "file:///org/b.org#L1,1");
    let hover = client
        .request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": 38 } }),
        )
        .unwrap();
    let value = hover["contents"]["value"].as_str().unwrap();
    assert!(value.starts_with("`LINK: id:abc`"), "{value}");
    assert!(value.contains("* Target") && value.contains("Body"), "{value}");
    let hover = client
        .request(
            "textDocument/hover",
            json!({ "textDocument": { "uri": uri }, "position": { "line": 6, "character": 20 } }),
        )
        .unwrap();
    assert_eq!(hover["contents"]["value"], "`LINK: https://orgmode.org`");

    // `./` and `../` taken out of a file's path; a URL with what a URI
    // cannot hold, encoded.
    let other = "file:///org/sub/c.org";
    client.open(other, "[[./../b.org]] [[https://example.com/é]] [[file:~nosuchuser-x/n.org]] [[file:~root/r.org]]\n");
    let links = client.request("textDocument/documentLink", json!({ "textDocument": { "uri": other } })).unwrap();
    let targets: Vec<Value> = links.as_array().unwrap().iter().map(|link| link["target"].clone()).collect();
    // `~name/` is the home of that user; with no such user, a directory
    // named so, as `expand-file-name` makes it.
    let root = if cfg!(target_os = "macos") { "file:///var/root/r.org" } else { "file:///root/r.org" };
    assert_eq!(
        targets,
        [
            json!("file:///org/b.org"),
            json!("https://example.com/%C3%A9"),
            json!("file:///org/sub/~nosuchuser-x/n.org"),
            json!(root),
        ]
    );
}

/// Backlinks (`textDocument/references`) of an entry: links by its ID,
/// its headline or its `CUSTOM_ID`, in the same file and others, also
/// from a link to it; and `workspace/symbol` over the headlines.
#[test]
fn finds_backlinks_and_workspace_symbols() {
    let mut client = Client::editor(clock(), None);
    let a = "file:///org/a.org";
    client.open(a, "* Target\n:PROPERTIES:\n:ID: abc\n:CUSTOM_ID: tgt\n:END:\n* Other\n[[*Target]] and [[#tgt][t]]\n");
    client.open("file:///org/b.org", "* B\n[[id:abc][x]] [[file:a.org::*Target]] [[file:a.org::*Other]]\n");
    let references = |client: &mut Client, uri: &str, line: u32, character: u32, declaration: bool| {
        let found = client
            .request(
                "textDocument/references",
                json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character },
                    "context": { "includeDeclaration": declaration } }),
            )
            .unwrap();
        found
            .as_array()
            .unwrap()
            .iter()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location["uri"].as_str().unwrap().trim_start_matches("file:///org/"),
                    location["range"]["start"]["line"],
                    location["range"]["start"]["character"]
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(references(&mut client, a, 0, 3, false), ["a.org:6:0", "a.org:6:16", "b.org:1:0", "b.org:1:14"]);
    assert_eq!(
        references(&mut client, a, 3, 0, true),
        ["a.org:0:0", "a.org:6:0", "a.org:6:16", "b.org:1:0", "b.org:1:14"]
    );
    // From a link: the backlinks of the entry it leads to.
    assert_eq!(references(&mut client, "file:///org/b.org", 1, 45, false), ["b.org:1:38"]);
    let symbols = client.request("workspace/symbol", json!({ "query": "tg" })).unwrap();
    let names: Vec<(Value, Value)> = symbols
        .as_array()
        .unwrap()
        .iter()
        .map(|symbol| (symbol["name"].clone(), symbol["containerName"].clone()))
        .collect();
    assert_eq!(names, vec![(json!("Target"), json!("a.org"))]);
}

/// `textDocument/rename` of a headline: its title and the links that
/// search for it, in every file (not those by ID); of a tag: in every
/// headline, aligned again, and in `#+FILETAGS:`.
#[test]
fn renames_headlines_and_tags() {
    let mut options = clock();
    options["org_tags_column"] = json!(0);
    let mut client = Client::editor(options, None);
    let a = "file:///org/a.org";
    let b = "file:///org/b.org";
    let a_text = "* TODO Old title :work:\n:PROPERTIES:\n:ID: abc\n:END:\n* Other\n[[*Old title][see]] [[id:abc]]\n";
    let b_text = "#+FILETAGS: :work:\n* B :work:x:\n[[file:a.org::*Old title]]\n";
    client.open(a, a_text);
    client.open(b, b_text);
    let prepared = client
        .request(
            "textDocument/prepareRename",
            json!({ "textDocument": { "uri": a }, "position": { "line": 0, "character": 3 } }),
        )
        .unwrap();
    assert_eq!(prepared["placeholder"], "Old title");
    assert_eq!(
        prepared["range"],
        json!({ "start": { "line": 0, "character": 7 }, "end": { "line": 0, "character": 16 } })
    );
    let renamed = |client: &mut Client, line: u32, character: u32, name: &str| {
        let edit = client
            .request(
                "textDocument/rename",
                json!({ "textDocument": { "uri": a }, "position": { "line": line, "character": character }, "newName": name }),
            )
            .unwrap();
        let mut texts = std::collections::BTreeMap::new();
        for change in edit["documentChanges"].as_array().unwrap() {
            let uri = change["textDocument"]["uri"].as_str().unwrap().to_string();
            let old = if uri == a { a_text } else { b_text };
            texts.insert(uri, apply(old, change["edits"].as_array().unwrap()));
        }
        texts
    };
    let texts = renamed(&mut client, 0, 3, "New title");
    assert_eq!(
        texts[a],
        "* TODO New title :work:\n:PROPERTIES:\n:ID: abc\n:END:\n* Other\n[[*New title][see]] [[id:abc]]\n"
    );
    assert_eq!(texts[b], "#+FILETAGS: :work:\n* B :work:x:\n[[file:a.org::*New title]]\n");
    let texts = renamed(&mut client, 0, 19, "job");
    assert_eq!(
        texts[a],
        "* TODO Old title :job:\n:PROPERTIES:\n:ID: abc\n:END:\n* Other\n[[*Old title][see]] [[id:abc]]\n"
    );
    assert_eq!(texts[b], "#+FILETAGS: :job:\n* B :job:x:\n[[file:a.org::*Old title]]\n");
}

/// `org-agenda-columns` (`C-c C-x C-c` in the agenda), through Emacs: the
/// columns of each entry's line and the summaries of the block, and a
/// value edited there changed in the entry's file.
#[test]
fn agenda_column_view_goes_to_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("agenda_column_view_goes_to_emacs: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    let mut config = "(setq org-columns-default-format \"%25ITEM %TODO %Effort{:}\")".to_string();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config = format!("(add-to-list 'load-path {dir:?}) {config}");
    }
    options["emacs_config"] = json!(config);
    let file = workspace("columns").join("tasks.org");
    let text = "* TODO Write\n:PROPERTIES:\n:Effort: 1:00\n:END:\n* TODO Read\n:PROPERTIES:\n:Effort: 0:30\n:END:\n";
    std::fs::write(&file, text).unwrap();
    let uri = format!("file://{}", file.display());
    let mut client = Client::editor(options, None);
    client.open(&uri, text);
    let run = |client: &mut Client, command: &str, line: u32, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }))
    };
    run(&mut client, "org.agenda.dispatch", 0, json!({ "input": "t" })).unwrap();
    client.settle();
    let view = client.view_text(VIEW);
    let line_of = |head: &str| view.lines().position(|line| line.ends_with(head)).unwrap() as u32;
    let (write, read) = (line_of("TODO Write"), line_of("TODO Read"));
    // What column view shows, once Emacs has said.
    let shown = |client: &mut Client| -> Value {
        let start = std::time::Instant::now();
        loop {
            if let Some(found) = client.notifications.iter().rev().find(|note| note.method == "org-lsp/columns") {
                return found.params.clone();
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(20), "column view shows");
            std::thread::sleep(std::time::Duration::from_millis(100));
            client.settle();
        }
    };
    run(&mut client, "org.agenda.columns", write, json!({})).unwrap();
    let columns = shown(&mut client);
    assert_eq!(columns["uri"], VIEW);
    assert_eq!(
        columns["header"].as_str().unwrap().split('|').map(str::trim).collect::<Vec<_>>(),
        ["ITEM", "TODO", "Effort", ""]
    );
    let row = |columns: &Value, line: u32| -> Vec<String> {
        let row = columns["lines"].as_array().unwrap().iter().find(|row| row[0] == json!(line)).expect("a row");
        row[2].as_array().unwrap().iter().map(|value| value.as_str().unwrap().to_string()).collect()
    };
    assert_eq!(row(&columns, write), ["Write", "TODO", "1:00"]);
    assert_eq!(row(&columns, read), ["Read", "TODO", "0:30"]);
    // The block's header sums the efforts.
    assert_eq!(row(&columns, 0)[2], "1:30", "{columns}");
    // `e` on the effort of `Read`: asked, then changed in its file.
    client.notifications.clear();
    let asked = run(&mut client, "org.columns.edit", read, json!({ "column": 2 })).unwrap();
    assert_eq!(asked["input"]["prompt"], "Edit: ", "{asked}");
    client.received.clear();
    run(&mut client, "org.columns.edit", read, json!({ "column": 2, "input": "2:00" })).unwrap();
    let start = std::time::Instant::now();
    while !client.received.iter().any(|request| request.method == "workspace/applyEdit") {
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "the file is edited");
        std::thread::sleep(std::time::Duration::from_millis(100));
        client.settle();
    }
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").unwrap();
    let (edited, edits) = edits_of(edit);
    assert_eq!(edited, uri);
    assert!(apply(text, &edits).contains(":EFFORT:   2:00"), "{}", apply(text, &edits));
    // `q`: column view off.
    client.notifications.clear();
    run(&mut client, "org.columns.quit", read, json!({})).unwrap();
    assert_eq!(shown(&mut client)["lines"], Value::Null);
    client.shutdown();
}

/// `org-agenda-view-columns-initially`: a new agenda shows column view
/// at once (through Emacs).
#[test]
fn agenda_opens_in_column_view() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("agenda_opens_in_column_view: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    let mut config = "(setq org-columns-default-format \"%25ITEM %TODO %Effort{:}\")".to_string();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config = format!("(add-to-list 'load-path {dir:?}) {config}");
    }
    options["emacs_config"] = json!(config);
    options["org_agenda_view_columns_initially"] = json!(true);
    let file = workspace("columns-initially").join("tasks.org");
    let text = "* TODO Write\n:PROPERTIES:\n:Effort: 1:00\n:END:\n";
    std::fs::write(&file, text).unwrap();
    let uri = format!("file://{}", file.display());
    let mut client = Client::editor(options, None);
    client.open(&uri, text);
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 }, "input": "t" });
    client
        .request("workspace/executeCommand", json!({ "command": "org.agenda.dispatch", "arguments": [context] }))
        .unwrap();
    let start = std::time::Instant::now();
    let columns = loop {
        client.settle();
        if let Some(found) = client.notifications.iter().rev().find(|note| note.method == "org-lsp/columns") {
            break found.params.clone();
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "column view shows");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert_eq!(columns["uri"], VIEW);
    assert_eq!(
        columns["header"].as_str().unwrap().split('|').map(str::trim).collect::<Vec<_>>(),
        ["ITEM", "TODO", "Effort", ""]
    );
    client.shutdown();
}

/// Several TODO sequences: `org.todo` cycles within the entry's sequence
/// and, from no keyword, back into the one it was last in; `C-S-<right>`
/// switches to the next sequence and says which it is.
#[test]
fn cycles_within_todo_sequences_and_switches_sets() {
    let mut options = clock();
    options["org_todo_keywords"] = json!([["TODO", "|", "DONE"], ["REPORT", "BUG", "|", "FIXED"]]);
    let capabilities = json!({
        "workspace": { "workspaceEdit": { "documentChanges": true } },
        "general": { "positionEncodings": ["utf-8"] }
    });
    let mut client = Client::start(capabilities, options, None);
    const URI: &str = "file:///org/sets.org";
    let mut text = "* BUG Crash\n".to_string();
    client.open(URI, &text);
    let state = |client: &mut Client, command: &str, text: &mut String| {
        client.edit(command, URI, (0, 0), json!({}), text);
        text.lines().next().unwrap().to_string()
    };
    assert_eq!(state(&mut client, "org.todo", &mut text), "* FIXED Crash");
    assert_eq!(state(&mut client, "org.todo", &mut text), "* Crash", "the last state of the sequence clears it");
    assert_eq!(state(&mut client, "org.todo", &mut text), "* REPORT Crash", "back into the sequence it was in");
    // Shift-right walks all keywords, across sequences.
    assert_eq!(state(&mut client, "org.todo.previous", &mut text), "* DONE Crash");
    // Emacs says which set it is, with the command's result.
    client.received.clear();
    let context = json!({ "textDocument": { "uri": URI }, "position": { "line": 0, "character": 0 } });
    let result = client
        .request("workspace/executeCommand", json!({ "command": "org.todo.nextset", "arguments": [context] }))
        .unwrap();
    assert_eq!(result["message"], "Keyword-Set 2/2: REPORT BUG FIXED");
    client.settle();
    let request = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    text = apply(&text, &edits_of(request).1);
    assert_eq!(text, "* REPORT Crash\n");
    client.file_version += 1;
    let change =
        json!({ "textDocument": { "uri": URI, "version": client.file_version }, "contentChanges": [{ "text": text }] });
    client.notify("textDocument/didChange", change);
    client.settle();
    assert_eq!(state(&mut client, "org.todo.nextset", &mut text), "* TODO Crash", "round to the first");
    assert_eq!(state(&mut client, "org.todo.previousset", &mut text), "* REPORT Crash");
    client.shutdown();
}

/// `org-link-preview` (`C-c C-x C-v`): the links to image files of the
/// current section, of the link at the cursor, or of the whole file, for
/// an editor that shows images; nothing for one that cannot.
#[test]
fn previews_the_images_of_links() {
    let directory = std::env::temp_dir().join(format!("org-lsp-previews-{}", std::process::id()));
    std::fs::create_dir_all(directory.join("img")).unwrap();
    std::fs::write(directory.join("img/a.png"), b"png").unwrap();
    std::fs::write(directory.join("b.png"), b"png").unwrap();
    let file = directory.join("notes.org");
    let uri = format!("file://{}", file.display());
    let text =
        "#+STARTUP: inlineimages\n* One\n[[file:img/a.png]] [[./missing.png]] [[file:b.png][B]]\n* Two\n[[./b.png]]\n";
    let capabilities = json!({ "experimental": { "orgImages": true }, "general": { "positionEncodings": ["utf-8"] } });
    let mut client = Client::start(capabilities.clone(), clock(), None);
    client.open(&uri, text);
    let preview = |client: &mut Client, line: u32, character: u32, extra: Value| {
        let mut context =
            json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        let result = client
            .request("workspace/executeCommand", json!({ "command": "org.link.preview", "arguments": [context] }))
            .unwrap();
        result["preview"].clone()
    };
    let paths = |preview: &Value| -> Vec<String> {
        preview["items"].as_array().unwrap().iter().map(|item| item["path"].as_str().unwrap().to_string()).collect()
    };
    // The section of the cursor: the existing image without a description.
    let section = preview(&mut client, 1, 0, json!({}));
    assert_eq!(section["scope"], "current section");
    assert_eq!(section["remove"], false);
    assert_eq!(paths(&section), [directory.join("img/a.png").to_string_lossy()]);
    assert_eq!(
        section["items"][0]["range"],
        json!({ "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 18 } })
    );
    // With 1, links with a description too.
    assert_eq!(paths(&preview(&mut client, 1, 0, json!({ "count": 1 }))).len(), 2);
    // On a link, that link, shown or hidden.
    let at = preview(&mut client, 4, 2, json!({}));
    assert_eq!((at["scope"].as_str(), at["remove"].is_null()), (Some("image at point"), true));
    assert_eq!(paths(&at), [directory.join("b.png").to_string_lossy()]);
    // C-u clears the section; C-u C-u shows the whole file.
    assert_eq!(preview(&mut client, 1, 0, json!({ "count": 4 }))["remove"], true);
    assert_eq!(paths(&preview(&mut client, 1, 0, json!({ "count": 16 }))).len(), 2);
    // `#+STARTUP: inlineimages`: the whole file when it opens.
    let startup = preview(&mut client, 0, 0, json!({ "startup": true }));
    assert_eq!((startup["scope"].as_str(), paths(&startup).len()), (Some("buffer"), 2));
    client.shutdown();

    // How wide each shows: at its own width, `org-image-max-width` at most
    // (`fill-column`, 70 columns); with `org-image-actual-width` nil, the
    // `:width` of `#+ATTR_ORG:` or a part of the window.
    let sized = "#+ATTR_ORG: :width 100\n[[file:b.png]]\n\n#+ATTR_HTML: :width 50%\n[[file:b.png]]\n";
    let mut options = clock();
    options["org_image_actual_width"] = json!(false);
    let mut client = Client::start(capabilities.clone(), options, None);
    client.open(&uri, sized);
    let whole = preview(&mut client, 0, 0, json!({ "count": 16 }));
    let widths: Vec<(Value, Value)> = whole["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["width"].clone(), item["maxWidth"].clone()))
        .collect();
    assert_eq!(widths, [(json!({ "pixels": 100.0 }), Value::Null), (json!({ "fraction": 0.5 }), Value::Null)]);
    client.shutdown();
    let mut client = Client::start(capabilities, clock(), None);
    client.open(&uri, sized);
    let whole = preview(&mut client, 0, 0, json!({ "count": 16 }));
    assert_eq!(whole["items"][0]["maxWidth"], json!({ "columns": 70 }));
    assert!(whole["items"][0].get("width").is_none());
    client.shutdown();

    // An editor that cannot show images is told so.
    let mut client = Client::start(json!({}), clock(), None);
    client.open(&uri, text);
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 } });
    let result = client
        .request("workspace/executeCommand", json!({ "command": "org.link.preview", "arguments": [context] }))
        .unwrap();
    assert_eq!(result["message"], "This editor cannot show images");
    client.shutdown();
    let _ = std::fs::remove_dir_all(&directory);
}

/// A tiny HTTP server for the remote images: `/a.png` and `/b.png` are
/// pictures; `/slow.png` too, after half a second; `/huge.png` is
/// 21 MB with no `Content-Length`; a path with `a,b` or `1-3` in it, or
/// ending in `-long.png`, is a picture; anything else is not found. It
/// counts the requests it answered, by path.
fn image_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let counted = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            // The rest of the request's head.
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
            }
            counted.lock().unwrap().push(path.clone());
            let picture =
                |name: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\npng {name}");
            let response = match path.as_str() {
                "/a.png" | "/b.png" => picture(&path[1..2]),
                "/slow.png" => {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    picture("s")
                }
                "/huge.png" => {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                    let chunk = vec![0u8; 1 << 20];
                    for _ in 0..21 {
                        let _ = stream.write_all(&chunk);
                    }
                    continue;
                }
                _ if path.contains("a,b") || path.contains("1-3") => picture("g"),
                _ if path.ends_with("-long.png") => picture("l"),
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (base, asked)
}

/// `org-display-remote-inline-images`: the images of URLs are downloaded
/// (by `curl`) into a directory of the server's and shown as files, once
/// `org-resource-download-policy` allows it, or the answer to the question
/// Emacs asks (`org--confirm-resource-safe`); `cache` downloads each once.
#[test]
fn previews_remote_images() {
    if !std::process::Command::new("curl").arg("--version").output().is_ok_and(|out| out.status.success()) {
        eprintln!("previews_remote_images: no curl, skipped");
        return;
    }
    let (base, asked) = image_server();
    let directory = std::env::temp_dir().join(format!("org-lsp-remote-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("notes.org");
    let uri = format!("file://{}", file.display());
    let a = format!("{base}/a.png");
    let text = format!("* Pictures\n[[{a}]]\n{base}/b.png\n[[{base}/missing.png]]\n");
    let capabilities = json!({ "experimental": { "orgImages": true }, "general": { "positionEncodings": ["utf-8"] } });
    // With images to download, the command answers at once, and the
    // preview comes in `org-lsp/images` once they are there.
    let run = |client: &mut Client, context: &Value| {
        let result = client
            .request("workspace/executeCommand", json!({ "command": "org.link.preview", "arguments": [context] }))
            .unwrap();
        if !result.is_null() {
            return result;
        }
        let images = |client: &mut Client| {
            client.notifications.iter().position(|notification| notification.method == "org-lsp/images")
        };
        client.wait_until(|client| images(client).is_some());
        let at = images(client).unwrap();
        json!({ "preview": client.notifications.remove(at).params })
    };
    let start = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "count": 16 });
    let paths = |result: &Value| -> Vec<String> {
        result["preview"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| std::fs::read_to_string(item["path"].as_str().unwrap()).unwrap())
            .collect()
    };
    let said = |client: &mut Client| -> Vec<String> {
        client.settle();
        client
            .notifications
            .drain(..)
            .filter(|notification| notification.method == "window/showMessage")
            .map(|notification| notification.params["message"].as_str().unwrap().to_string())
            .collect()
    };
    // `skip`, as by default: no URL is downloaded.
    let mut client = Client::start(capabilities.clone(), clock(), None);
    client.open(&uri, &text);
    assert_eq!(paths(&run(&mut client, &start)), Vec::<String>::new());
    client.shutdown();
    assert!(asked.lock().unwrap().is_empty());

    // `download`, asking first: the question about each URL in turn, and
    // each answer runs the command again with those so far.
    let mut options = clock();
    options["org_display_remote_inline_images"] = json!("download");
    let mut client = Client::start(capabilities.clone(), options.clone(), None);
    client.open(&uri, &text);
    let question = run(&mut client, &start);
    let input = &question["input"];
    assert_eq!(input["kind"], "key");
    let truename = std::fs::canonicalize(&directory).unwrap().join("notes.org");
    assert_eq!(
        input["prompt"],
        format!("An org-mode document would like to download {a}, which is not considered safe. Please type y, n, f, d, or !: ")
    );
    let keys: Vec<&str> =
        input["choices"].as_array().unwrap().iter().map(|choice| choice["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["!", "d", "f", "y", "n"]);
    assert_eq!(
        input["choices"][2]["label"],
        format!("to download this resource, and permanently mark all resources in {} as safe.", truename.display())
    );
    let answer = |client: &mut Client, mut context: Value, result: &Value, key: &str| {
        for (name, value) in result["input"]["context"].as_object().unwrap() {
            context[name] = value.clone();
        }
        context["input"] = json!(key);
        (run(client, &context), context)
    };
    // `y` for the first, `n` for the second: one image, and what Emacs says
    // of the other; the missing one is asked about and not found.
    let (second, context) = answer(&mut client, start.clone(), &question, "y");
    assert_eq!(second["input"]["context"]["step"], format!("{base}/b.png"));
    let (third, context) = answer(&mut client, context, &second, "n");
    assert_eq!(third["input"]["context"]["step"], format!("{base}/missing.png"));
    let (done, _) = answer(&mut client, context, &third, "y");
    assert_eq!(paths(&done), ["png a"]);
    let path = done["preview"]["items"][0]["path"].as_str().unwrap().to_string();
    assert!(!path.starts_with(&directory.to_string_lossy().to_string()), "{path}");
    assert_eq!(
        said(&mut client),
        [
            format!("The remote resource \"{base}/b.png\" is considered unsafe, and will not be downloaded."),
            format!("Unable to fetch file from \"{base}/missing.png\""),
        ]
    );
    // `y` was for this once: asked again. `f` marks what the file asks for
    // safe for the session (`d` would not do for a URL with a port, as in
    // Emacs): nothing more is asked, and each shows downloaded anew.
    let question = run(&mut client, &start);
    assert_eq!(question["input"]["context"]["step"], a);
    let (done, _) = answer(&mut client, start.clone(), &question, "f");
    assert_eq!(paths(&done), ["png a", "png b"]);
    let before = asked.lock().unwrap().len();
    let again = run(&mut client, &start);
    assert_eq!(paths(&again), ["png a", "png b"]);
    assert_eq!(asked.lock().unwrap().len(), before + 3);
    // Into the same file for the same URL: one file each.
    assert_eq!(again["preview"]["items"], done["preview"]["items"]);
    let images =
        std::path::Path::new(again["preview"]["items"][0]["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
    assert_eq!(std::fs::read_dir(&images).unwrap().count(), 2);
    assert_eq!(
        client.request(
            "workspace/executeCommand",
            json!({ "command": "org.link.preview", "arguments": [start.clone()] })
        ),
        Ok(Value::Null)
    );
    client.wait_until(|client| client.notifications.iter().any(|notification| notification.method == "org-lsp/images"));
    client.notifications.clear();
    // When the file opens, nothing is asked.
    client.shutdown();
    let mut client = Client::start(capabilities.clone(), options.clone(), None);
    client.open(&uri, &format!("#+STARTUP: inlineimages\n{text}"));
    let startup = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "startup": true });
    assert_eq!(paths(&run(&mut client, &startup)), Vec::<String>::new());
    client.shutdown();

    // `cache`, the URLs safe by `org_safe_remote_resources`: downloaded once.
    options["org_display_remote_inline_images"] = json!("cache");
    options["org_safe_remote_resources"] = json!([format!("\\`{}/", base.replace('.', "\\."))]);
    let mut client = Client::start(capabilities.clone(), options.clone(), None);
    client.open(&uri, &text);
    asked.lock().unwrap().clear();
    assert_eq!(paths(&run(&mut client, &start)), ["png a", "png b"]);
    assert_eq!(paths(&run(&mut client, &start)), ["png a", "png b"]);
    assert_eq!(
        asked.lock().unwrap().iter().filter(|path| path.ends_with(".png") && !path.contains("missing")).count(),
        2
    );
    client.shutdown();

    // `safe` with none safe, or `false`: nothing is downloaded.
    for policy in [json!("safe"), json!(false)] {
        options["org_safe_remote_resources"] = json!([]);
        options["org_resource_download_policy"] = policy;
        let mut client = Client::start(capabilities.clone(), options.clone(), None);
        client.open(&uri, &text);
        asked.lock().unwrap().clear();
        assert_eq!(paths(&run(&mut client, &start)), Vec::<String>::new());
        assert!(asked.lock().unwrap().is_empty());
        client.shutdown();
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// The images of files show at once, and the preview comes again with
/// the downloads; a URL is downloaded as it is written, not as a pattern
/// of URLs (`{a,b}`, `[1-3]`), one too large is not, nor is one whose
/// name is too long for a file's lost. The previews download one after
/// the other, and one whose document changed before its turn does not.
#[test]
fn remote_images_download_in_turn_as_written() {
    if !std::process::Command::new("curl").arg("--version").output().is_ok_and(|out| out.status.success()) {
        eprintln!("remote_images_download_in_turn_as_written: no curl, skipped");
        return;
    }
    let (base, asked) = image_server();
    let directory = std::env::temp_dir().join(format!("org-lsp-remote-turn-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("local.png"), "png local").unwrap();
    let uri = |name: &str| format!("file://{}", directory.join(name).display());
    let capabilities = json!({ "experimental": { "orgImages": true }, "general": { "positionEncodings": ["utf-8"] } });
    let mut options = clock();
    options["org_display_remote_inline_images"] = json!("download");
    options["org_safe_remote_resources"] = json!([format!("\\`{}/", base.replace('.', "\\."))]);
    let mut client = Client::start(capabilities, options, None);
    let preview = |client: &mut Client, uri: &str| {
        let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "count": 16 });
        client
            .request("workspace/executeCommand", json!({ "command": "org.link.preview", "arguments": [context] }))
            .unwrap()
    };
    let images = |client: &mut Client| -> Vec<Value> {
        client.settle();
        let (images, others) =
            client.notifications.drain(..).partition(|notification| notification.method == "org-lsp/images");
        client.notifications = others;
        images.into_iter().map(|notification| notification.params).collect()
    };
    let contents = |preview: &Value| -> Vec<String> {
        preview["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| std::fs::read_to_string(item["path"].as_str().unwrap()).unwrap())
            .collect()
    };
    let long = format!("{}-long.png", "n".repeat(300));
    let text = format!(
        "* Pictures\n[[file:local.png]]\n{base}/x{{a,b}}.png\n[[{base}/y\\[1-3\\].png]]\n{base}/huge.png\n{base}/{long}\n"
    );
    client.open(&uri("pictures.org"), &text);
    let answered = preview(&mut client, &uri("pictures.org"));
    assert_eq!(contents(&answered["preview"]), ["png local"]);
    client.wait_until(|client| client.notifications.iter().any(|notification| notification.method == "org-lsp/images"));
    let later = images(&mut client);
    assert_eq!(later.len(), 1);
    assert_eq!(contents(&later[0]), ["png local", "png g", "png g", "png l"]);
    let said: Vec<Value> = client
        .notifications
        .drain(..)
        .filter(|notification| notification.method == "window/showMessage")
        .map(|notification| notification.params["message"].clone())
        .collect();
    assert_eq!(said, [json!(format!("Unable to fetch file from \"{base}/huge.png\""))]);
    // One request for each URL, its path as written.
    let requests = asked.lock().unwrap().clone();
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert!(requests.iter().filter(|path| path.contains("a,b")).count() == 1, "{requests:?}");
    assert!(requests.iter().filter(|path| path.contains("1-3")).count() == 1, "{requests:?}");
    // No part of a large download is left.
    let files = std::path::Path::new(later[0]["items"][1]["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
    assert_eq!(std::fs::read_dir(&files).unwrap().count(), 3);

    // In turn: the slow one first; the second, changed before its turn,
    // is not downloaded; the third comes after the first.
    asked.lock().unwrap().clear();
    client.open(&uri("slow.org"), &format!("{base}/slow.png\n"));
    client.open(&uri("changed.org"), &format!("{base}/b.png\n"));
    client.open(&uri("third.org"), &format!("{base}/a.png\n"));
    for name in ["slow.org", "changed.org", "third.org"] {
        assert_eq!(preview(&mut client, &uri(name)), Value::Null);
    }
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri("changed.org"), "version": 2 }, "contentChanges": [{ "text": "Changed\n" }] }),
    );
    client.wait_until(|client| {
        client.notifications.iter().filter(|notification| notification.method == "org-lsp/images").count() == 2
    });
    let sent = images(&mut client);
    let sent: Vec<(&str, Vec<String>)> =
        sent.iter().map(|preview| (preview["uri"].as_str().unwrap(), contents(preview))).collect();
    assert_eq!(
        sent,
        [(uri("slow.org").as_str(), vec!["png s".to_string()]), (uri("third.org").as_str(), vec!["png a".to_string()])]
    );
    assert_eq!(*asked.lock().unwrap(), ["/slow.png", "/a.png"]);
    client.shutdown();
    let _ = std::fs::remove_dir_all(&directory);
}

/// The same preview asked again while a download runs downloads once:
/// of those waiting, only the last goes on, and with `cache` it finds the
/// file there.
#[test]
fn previews_asked_again_download_once() {
    if !std::process::Command::new("curl").arg("--version").output().is_ok_and(|out| out.status.success()) {
        eprintln!("previews_asked_again_download_once: no curl, skipped");
        return;
    }
    let (base, asked) = image_server();
    let directory = std::env::temp_dir().join(format!("org-lsp-remote-again-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let uri = format!("file://{}", directory.join("slow.org").display());
    let capabilities = json!({ "experimental": { "orgImages": true }, "general": { "positionEncodings": ["utf-8"] } });
    let mut options = clock();
    options["org_display_remote_inline_images"] = json!("cache");
    options["org_safe_remote_resources"] = json!([format!("\\`{}/", base.replace('.', "\\."))]);
    let mut client = Client::start(capabilities, options, None);
    client.open(&uri, &format!("{base}/slow.png\n"));
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "count": 16 });
    for _ in 0..3 {
        let answered = client
            .request("workspace/executeCommand", json!({ "command": "org.link.preview", "arguments": [context] }))
            .unwrap();
        assert_eq!(answered, Value::Null);
    }
    let sent = |client: &Client| {
        client.notifications.iter().filter(|notification| notification.method == "org-lsp/images").count()
    };
    client.wait_until(|client| sent(client) == 2);
    client.settle();
    assert_eq!(sent(&client), 2);
    for notification in client.notifications.iter().filter(|notification| notification.method == "org-lsp/images") {
        let path = notification.params["items"][0]["path"].as_str().unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "png s");
    }
    assert_eq!(*asked.lock().unwrap(), ["/slow.png"]);
    client.shutdown();
    let _ = std::fs::remove_dir_all(&directory);
}

/// `org-latex-preview` (`C-c C-x C-l`): Emacs makes the images of the
/// fragments as Org does (`org--latex-preview-region`), and the server says
/// where each one goes (`org-lsp/images`). Programs stand in for `latex`
/// and `dvipng` here, which make a picture with ImageMagick.
#[test]
fn previews_latex_through_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    let convert = std::process::Command::new("convert").arg("-version").output().is_ok_and(|out| out.status.success());
    if !found || !convert {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none() || !convert, "Emacs is required but not found");
        eprintln!("previews_latex_through_emacs: no Emacs or ImageMagick, skipped");
        return;
    }
    let directory = std::env::temp_dir().join(format!("org-lsp-latex-{}", std::process::id()));
    let bin = directory.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // latex -interaction nonstopmode -output-directory DIR FILE.tex
    std::fs::write(
        bin.join("latex"),
        "#!/bin/sh\nfor last; do :; done\nout=$(echo \"$@\" | sed 's/.*-output-directory \\([^ ]*\\).*/\\1/')\n\
         touch \"$out/$(basename \"$last\" .tex).dvi\"\n",
    )
    .unwrap();
    // dvipng … -o OUT FILE.dvi
    std::fs::write(
        bin.join("dvipng"),
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && out=$2; shift; done\nconvert -size 30x12 xc:white \"$out\"\n",
    )
    .unwrap();
    for program in ["latex", "dvipng"] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bin.join(program), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut options = clock();
    let mut config =
        format!("(setenv \"PATH\" (concat {:?} \":\" (getenv \"PATH\"))) (add-to-list 'exec-path {:?})", bin, bin);
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        config.push_str(&format!(" (add-to-list 'load-path {dir:?})"));
    }
    options["emacs_config"] = json!(config);
    let capabilities = json!({ "experimental": { "orgImages": true }, "general": { "positionEncodings": ["utf-8"] } });
    let mut client = Client::start(capabilities, options, None);
    let file = directory.join("math.org");
    let uri = format!("file://{}", file.display());
    client.open(&uri, "* Math\nEuler: $e^{i\\pi} = -1$ and \\(a^2\\).\n");
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } });
    let result = client
        .request("workspace/executeCommand", json!({ "command": "org.latex.preview", "arguments": [context] }))
        .unwrap();
    assert_eq!(result["message"], "Creating LaTeX previews...");
    let mut images = None;
    for _ in 0..1500 {
        client.settle();
        if let Some(found) = client.notifications.iter().find(|notification| notification.method == "org-lsp/images") {
            images = Some(found.params.clone());
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let images = images.expect("the images");
    assert_eq!(images["kind"], "latex");
    let items = images["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{images}");
    assert_eq!(
        items[0]["range"],
        json!({ "start": { "line": 1, "character": 7 }, "end": { "line": 1, "character": 22 } })
    );
    let path = items[0]["path"].as_str().unwrap();
    assert!(path.starts_with(&directory.join("ltximg").to_string_lossy().to_string()), "{path}");
    assert!(std::path::Path::new(path).is_file(), "{path}");
    client.shutdown();
    let _ = std::fs::remove_dir_all(&directory);
}

/// org-roam, switched on: the nodes of its directory are offered by their
/// titles and aliases, visited, linked to, and a title no node has makes
/// a node in a new file, linked to where the capture started.
/// `org-roam-node-formatter`: the description of an inserted link.
#[test]
fn formats_inserted_roam_links() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-formatter-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = ":PROPERTIES:\n:ID:       a-id\n:ROAM_ALIASES: Alpha\n:END:\n#+title: A note\n#+filetags: :one:\n\nText.\n";
    std::fs::write(root.join("a.org"), a).unwrap();
    let a_uri = format!("file://{}", root.join("a.org").display());
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    options["org_roam_node_formatter"] = json!("${title} (${file}) ${tags}");
    let mut client = Client::editor(options, None);
    client.open(&a_uri, a);
    let answer = json!({
        "textDocument": { "uri": a_uri }, "position": { "line": 7, "character": 0 },
        "step": "node", "input": "Alpha",
    });
    client
        .request("workspace/executeCommand", json!({ "command": "org.roam.node.insert", "arguments": [answer] }))
        .unwrap();
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    assert_eq!(apply(a, &edits_of(edit).1), a.replace("Text.", "[[id:a-id][Alpha (a.org) #one]]Text."));
    client.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn finds_links_and_captures_roam_nodes() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let a = ":PROPERTIES:\n:ID:       a-id\n:ROAM_ALIASES: Alpha\n:END:\n#+title: A note\n\nText.\n";
    std::fs::write(root.join("a.org"), a).unwrap();
    std::fs::write(root.join("sub/b.org"), "#+title: B\n* Heading B\n:PROPERTIES:\n:ID:       b-id\n:END:\n").unwrap();
    // An attachment is no note.
    std::fs::write(root.join("data/x.org"), ":PROPERTIES:\n:ID:       x-id\n:END:\n#+title: X\n").unwrap();
    let a_uri = format!("file://{}", root.join("a.org").display());
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let at = |line: u32| json!({ "textDocument": { "uri": a_uri }, "position": { "line": line, "character": 0 } });

    // Off, the commands say so.
    let mut client = Client::editor(clock(), None);
    let off = run(&mut client, "org.roam.node.find", &at(0));
    assert_eq!(off, Err("org-roam is off: set org_roam_enabled to use it".to_string()));
    client.shutdown();

    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    let mut client = Client::editor(options, None);
    client.open(&a_uri, a);
    let asked = run(&mut client, "org.roam.node.find", &at(0)).unwrap();
    assert_eq!(asked["input"]["prompt"], "Node");
    let mut offered: Vec<&str> =
        asked["input"]["completions"].as_array().unwrap().iter().map(|line| line.as_str().unwrap()).collect();
    offered.sort();
    assert_eq!(offered, ["A note", "Alpha", "Heading B"]);
    // An answer that names a node visits it.
    let mut answer = at(0);
    answer["step"] = json!("node");
    answer["input"] = json!("Heading B");
    run(&mut client, "org.roam.node.find", &answer).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the node");
    assert_eq!(show.params["uri"], format!("file://{}", root.join("sub/b.org").display()));
    assert_eq!(show.params["selection"]["start"], json!({ "line": 1, "character": 0 }));
    // An `id:` link to a node whose file is neither open nor an agenda
    // file: org-roam's files are where IDs are looked for too.
    let c_uri = format!("file://{}", root.join("unsaved.org").display());
    client.open(&c_uri, "See [[id:b-id][B]].\n");
    let link = json!({ "textDocument": { "uri": c_uri }, "position": { "line": 0, "character": 8 } });
    run(&mut client, "org.open", &link).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the node");
    assert_eq!(show.params["uri"], format!("file://{}", root.join("sub/b.org").display()));
    let found = client.request("textDocument/definition", link).unwrap();
    assert_eq!(found["uri"], format!("file://{}", root.join("sub/b.org").display()));

    // A link to a node, by its alias.
    let mut answer = at(6);
    answer["step"] = json!("node");
    answer["input"] = json!("Alpha");
    run(&mut client, "org.roam.node.insert", &answer).unwrap();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    assert_eq!(apply(a, &edits_of(edit).1), a.replace("Text.", "[[id:a-id][Alpha]]Text."));

    // A new node: the default template, a file of its own, and the link
    // once the capture is filed.
    answer["input"] = json!("New idea");
    run(&mut client, "org.roam.node.insert", &answer).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    assert!(buffer.ends_with("/CAPTURE-20260518103000-new_idea.org"), "{buffer}");
    let shown = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    let id = shown.lines().nth(1).unwrap().strip_prefix(":ID:       ").unwrap().to_string();
    // The whole file, the cursor on the line after the head.
    assert_eq!(shown, format!(":PROPERTIES:\n:ID:       {id}\n:END:\n#+title: New idea\n\n"));
    assert_eq!(show.params["selection"]["start"], json!({ "line": 4, "character": 0 }));
    client.open(&buffer, &format!(":PROPERTIES:\n:ID:       {id}\n:END:\n#+title: New idea\nBody.\n"));
    let done = run(
        &mut client,
        "org.capture.finish",
        &json!({ "textDocument": { "uri": buffer }, "position": { "line": 4, "character": 0 } }),
    );
    assert_eq!(done, Ok(json!({ "close": buffer })));
    let written = std::fs::read_to_string(root.join("20260518103000-new_idea.org")).unwrap();
    assert_eq!(written, format!(":PROPERTIES:\n:ID:       {id}\n:END:\n#+title: New idea\nBody.\n"));
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the link");
    assert_eq!(edits_of(edit).0, a_uri);
    assert_eq!(apply(a, &edits_of(edit).1), a.replace("Text.", &format!("[[id:{id}][New idea]]Text.")));
    // The new node is offered from now on.
    let asked = run(&mut client, "org.roam.node.find", &at(0)).unwrap();
    assert_eq!(asked["input"]["completions"][0], "New idea");
    client.shutdown();

    // Templates picked by key, and asking what `${source}` is.
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    options["org_roam_capture_templates"] = json!([
        { "key": "d", "description": "default", "type": "plain", "template": "%?",
          "target": ["file+head", "${slug}.org", "#+title: ${title}\n"] },
        { "key": "r", "description": "reference", "template": "* %?",
          "target": ["file+head", "refs/${slug}.org", "#+title: ${title}\n#+source: ${source}\n"] },
    ]);
    let mut client = Client::editor(options, None);
    let mut answer = at(0);
    answer["step"] = json!("node");
    answer["input"] = json!("A paper");
    let asked = run(&mut client, "org.roam.capture", &answer).unwrap();
    assert_eq!(asked["input"]["kind"], "key");
    assert_eq!(
        asked["input"]["choices"],
        json!([{ "key": "d", "label": "default" }, { "key": "r", "label": "reference" }])
    );
    for (key, value) in asked["input"]["context"].as_object().unwrap() {
        answer[key] = value.clone();
    }
    answer["input"] = json!("r");
    let asked = run(&mut client, "org.roam.capture", &answer).unwrap();
    assert_eq!(asked["input"]["prompt"], "source");
    for (key, value) in asked["input"]["context"].as_object().unwrap() {
        answer[key] = value.clone();
    }
    answer["input"] = json!("the web");
    run(&mut client, "org.roam.capture", &answer).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    assert!(buffer.ends_with("/CAPTURE-a_paper.org"), "{buffer}");
    let shown = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    assert_eq!(shown, "* \n");
    client.shutdown();

    // `immediate_finish` files the node at once, and `jump_to_captured`
    // shows it.
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    options["org_roam_capture_templates"] = json!([
        { "key": "q", "description": "quick", "type": "plain", "template": "Noted.",
          "target": ["file+head", "${slug}.org", "#+title: ${title}\n"],
          "immediate_finish": true, "jump_to_captured": true },
    ]);
    let mut client = Client::editor(options, None);
    let mut answer = at(0);
    answer["step"] = json!("node");
    answer["input"] = json!("Quick one");
    run(&mut client, "org.roam.capture", &answer).unwrap();
    let written = std::fs::read_to_string(root.join("quick_one.org")).unwrap();
    assert!(written.ends_with("#+title: Quick one\nNoted.\n"), "{written}");
    let shown: Vec<&str> = client
        .received
        .iter()
        .filter(|request| request.method == "window/showDocument")
        .map(|request| request.params["uri"].as_str().unwrap())
        .collect();
    assert_eq!(shown, [format!("file://{}", root.join("quick_one.org").display())]);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// org-roam-dailies: going to the day's note makes it, with its `ID`
/// and title, as Emacs does; capturing to it adds an entry; another day
/// by its count or a typed date; the next and previous notes.
#[test]
fn keeps_daily_notes_with_org_roam() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-dailies-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("daily")).unwrap();
    std::fs::write(root.join("daily/2026-05-10.org"), "#+title: 2026-05-10\n").unwrap();
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    let mut client = Client::editor(options, None);
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let shown = |client: &Client| {
        let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
        show.params["uri"].as_str().unwrap().to_string()
    };
    let today = root.join("daily/2026-05-18.org");
    let none = json!({});
    run(&mut client, "org.roam.dailies.goto.today", &none).unwrap();
    assert_eq!(shown(&client), format!("file://{}", today.display()));
    let written = std::fs::read_to_string(&today).unwrap();
    let id = written.lines().nth(1).unwrap().strip_prefix(":ID:       ").unwrap().to_string();
    assert_eq!(written, format!(":PROPERTIES:\n:ID:       {id}\n:END:\n#+title: 2026-05-18\n"));

    // A capture to it: an entry at its end.
    run(&mut client, "org.roam.dailies.capture.today", &none).unwrap();
    let buffer = shown(&client);
    assert!(buffer.ends_with("/CAPTURE-2026-05-18.org"), "{buffer}");
    assert_eq!(std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap(), "* \n");
    client.open(&buffer, "* Did a thing\n");
    let finish = json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 } });
    assert_eq!(run(&mut client, "org.capture.finish", &finish), Ok(json!({ "close": buffer })));
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the entry");
    assert_eq!(
        apply(&written, &edits_of(edit).1),
        format!(":PROPERTIES:\n:ID:       {id}\n:END:\n#+title: 2026-05-18\n* Did a thing\n")
    );

    // Two days back, and a typed date.
    run(&mut client, "org.roam.dailies.goto.yesterday", &json!({ "count": 2 })).unwrap();
    assert!(shown(&client).ends_with("/daily/2026-05-16.org"));
    let asked = run(&mut client, "org.roam.dailies.goto.date", &none).unwrap();
    assert_eq!(asked["input"]["prompt"], "Find daily-note");
    let mut answer = asked["input"]["context"].clone();
    answer["input"] = json!("2026-05-01");
    run(&mut client, "org.roam.dailies.goto.date", &answer).unwrap();
    assert!(shown(&client).ends_with("/daily/2026-05-01.org"));

    // The notes in order: 05-01, 05-10, 05-16, 05-18.
    let at = |name: &str| json!({ "textDocument": { "uri": format!("file://{}", root.join("daily").join(name).display()) } });
    run(&mut client, "org.roam.dailies.goto.next", &at("2026-05-10.org")).unwrap();
    assert!(shown(&client).ends_with("/daily/2026-05-16.org"));
    run(&mut client, "org.roam.dailies.goto.previous", &at("2026-05-10.org")).unwrap();
    assert!(shown(&client).ends_with("/daily/2026-05-01.org"));
    assert_eq!(
        run(&mut client, "org.roam.dailies.goto.next", &at("2026-05-18.org")),
        Err("Already at newest note".to_string())
    );
    let elsewhere = json!({ "textDocument": { "uri": format!("file://{}", root.join("x.org").display()) } });
    assert_eq!(run(&mut client, "org.roam.dailies.goto.next", &elsewhere), Err("Not in a daily-note".to_string()));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// org-roam-dailies in an editor that shows the date prompt: the date of
/// `org-roam-dailies-goto-date` and `-capture-date` is picked in its
/// calendar, which marks the days with a note, and its minibuffer line
/// starts with their prompt; `org-roam-dailies-find-directory` offers the
/// notes of the directory to visit.
#[test]
fn picks_the_day_of_a_daily_note_in_the_calendar() {
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let root = std::env::temp_dir().join(format!("org-lsp-roam-dailies-calendar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("daily/old")).unwrap();
    std::fs::write(root.join("daily/2026-05-10.org"), "#+title: 2026-05-10\n").unwrap();
    std::fs::write(root.join("daily/old/2026-04-30.org"), "#+title: 2026-04-30\n").unwrap();
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    let mut client = Client::with_date_prompt(options);
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let shown = |client: &Client| {
        let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("shown");
        show.params["uri"].as_str().unwrap().to_string()
    };
    let none = json!({});

    // The calendar opens on today, past dates preferred, the note of the
    // 10th marked.
    assert_eq!(run(&mut client, "org.roam.dailies.goto.date", &none), Ok(Value::Null));
    assert_eq!(shown(&client), PROMPT);
    let text = client.view_text(PROMPT);
    assert_eq!(text.lines().last(), Some("Find daily-note:  Date+time [2026-05-18]:    => <2026-05-18 Mon>"));
    let tokens =
        client.request("textDocument/semanticTokens/full", json!({ "textDocument": { "uri": PROMPT } })).unwrap();
    let legend = client.initialize["capabilities"]["semanticTokensProvider"]["legend"]["tokenTypes"].clone();
    let dailies = legend.as_array().unwrap().iter().position(|name| name == "calendarDailies").unwrap() as u64;
    let data = tokens["data"].as_array().unwrap();
    assert_eq!(data.chunks(5).filter(|token| token[3] == dailies).count(), 2, "{text}");
    // A day typed that has passed is this year's, not next year's.
    let typed = json!({ "textDocument": { "uri": PROMPT }, "position": { "line": 0, "character": 0 }, "input": "5-1" });
    assert_eq!(run(&mut client, "org.calendar.type", &typed), Ok(json!({ "close": PROMPT })));
    assert!(shown(&client).ends_with("/daily/2026-05-01.org"), "{}", shown(&client));
    assert!(root.join("daily/2026-05-01.org").exists());

    // Capturing to a day picked in the calendar: a day back from today.
    assert_eq!(run(&mut client, "org.roam.dailies.capture.date", &none), Ok(Value::Null));
    let text = client.view_text(PROMPT);
    assert!(text.lines().last().unwrap().starts_with("Capture to daily-note:  Date+time [2026-05-18]: "), "{text}");
    let on_prompt = json!({ "textDocument": { "uri": PROMPT }, "position": { "line": 0, "character": 0 } });
    run(&mut client, "org.calendar.day.earlier", &on_prompt).unwrap();
    assert_eq!(run(&mut client, "org.calendar.select", &on_prompt), Ok(json!({ "close": PROMPT })));
    assert!(shown(&client).ends_with("/CAPTURE-2026-05-17.org"), "{}", shown(&client));
    // With `C-u`, the note itself.
    run(&mut client, "org.roam.dailies.capture.date", &json!({ "count": 4 })).unwrap();
    assert!(client.view_text(PROMPT).lines().last().unwrap().starts_with("Find daily-note:  "));
    run(&mut client, "org.calendar.select", &on_prompt).unwrap();
    assert!(shown(&client).ends_with("/daily/2026-05-18.org"), "{}", shown(&client));

    // The directory: its notes, in the order of their names, to visit.
    let asked = run(&mut client, "org.roam.dailies.find.directory", &none).unwrap();
    let input = &asked["input"];
    assert_eq!(input["kind"], "choice");
    let labels: Vec<&str> =
        input["choices"].as_array().unwrap().iter().map(|choice| choice["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["2026-05-01.org", "2026-05-10.org", "2026-05-18.org", "old/2026-04-30.org"]);
    let mut answer = input["context"].clone();
    answer["input"] = json!("old/2026-04-30.org");
    assert_eq!(run(&mut client, "org.roam.dailies.find.directory", &answer), Ok(Value::Null));
    assert!(shown(&client).ends_with("/daily/old/2026-04-30.org"), "{}", shown(&client));
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// The calendar on its own (`org-goto-calendar`, `C-c >`), on the date of
/// the line's timestamp, and the keys org-journal adds to it: the entry
/// of the day read or displayed, the next and previous days with an
/// entry, a new entry for the day, a search of its week; with
/// `org_journal_follow_mode`, the day moved to shows.
#[test]
fn runs_org_journal_keys_in_the_calendar() {
    const PROMPT: &str = "org-agenda:/Org%20Date";
    let root = std::env::temp_dir().join(format!("org-lsp-journal-calendar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let directory = root.join("journal");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("20260512"), "* Tuesday, 05/12/26\n** 09:00 a\n").unwrap();
    std::fs::write(directory.join("20260515"), "* Friday, 05/15/26\n** 10:00 standup\nnotes\n").unwrap();
    let file_of = |name: &str| format!("file://{}", directory.join(name).display());
    let mut options = clock();
    options["org_journal_enabled"] = json!(true);
    options["org_journal_dir"] = json!(directory.display().to_string());
    let mut client = Client::with_date_prompt(options);
    let notes = format!("file://{}", root.join("notes.org").display());
    client.open(&notes, "* Meeting <2026-05-12 Tue>\n* Other\n");
    let run = |client: &mut Client, command: &str, argument: Value| {
        client.received.clear();
        client.notifications.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [argument] }));
        client.settle();
        result
    };
    let shown = |client: &Client| {
        client
            .received
            .iter()
            .rev()
            .find(|request| request.method == "window/showDocument")
            .map(|request| request.params.clone())
    };
    let on_prompt = json!({ "textDocument": { "uri": PROMPT }, "position": { "line": 0, "character": 0 } });

    // On the date of the line's timestamp: the calendar alone, no
    // minibuffer under it, the days with an entry marked.
    let at_meeting = json!({ "textDocument": { "uri": notes }, "position": { "line": 0, "character": 2 } });
    assert_eq!(run(&mut client, "org.goto.calendar", at_meeting), Ok(Value::Null));
    assert_eq!(shown(&client).unwrap()["uri"], PROMPT);
    let text = client.view_text(PROMPT);
    assert_eq!(text.lines().next(), Some("          April 2026                May 2026                June 2026"));
    assert!(!text.contains("Date+time") && !text.contains("=>"), "{text}");
    // `j r`: the 12th's entry, in another window.
    run(&mut client, "org.journal.read.entry", on_prompt.clone()).unwrap();
    let show = shown(&client).expect("the entry");
    assert_eq!(show["uri"], file_of("20260512"));
    assert_eq!((show["orgOtherWindow"].clone(), show["takeFocus"].clone()), (json!(true), json!(true)));
    assert!(client.notifications.iter().any(|notification| notification.method == "org-lsp/folds"));
    // A key that answers a date prompt has nothing to answer.
    assert!(run(&mut client, "org.calendar.select", on_prompt.clone())
        .unwrap_err()
        .starts_with("No date is asked for"));

    // `]`: the 15th, where org-journal says there is none after; `j d`
    // shows its entry, the cursor staying in the calendar.
    let moved = run(&mut client, "org.journal.next.entry", on_prompt.clone()).unwrap();
    assert_eq!(moved["message"], "No journal entry after this one");
    run(&mut client, "org.journal.display.entry", on_prompt.clone()).unwrap();
    let show = shown(&client).expect("the entry");
    assert_eq!(show["uri"], file_of("20260515"));
    assert_eq!((show["orgOtherWindow"].clone(), show["takeFocus"].clone()), (json!(true), json!(false)));
    // `j s w`: the string, then the results of the week of the 15th.
    let asked = run(&mut client, "org.journal.search.calendar.week", on_prompt.clone()).unwrap();
    assert_eq!(asked["input"]["context"]["day"], "2026-05-15");
    let mut answer = on_prompt.clone();
    answer["step"] = json!("search");
    answer["day"] = json!("2026-05-15");
    answer["input"] = json!("standup");
    run(&mut client, "org.journal.search.calendar.week", answer).unwrap();
    let results = shown(&client).expect("the results")["uri"].as_str().unwrap().to_string();
    let text = std::fs::read_to_string(results.strip_prefix("file://").unwrap()).unwrap();
    assert!(
        text.starts_with("Search results for \"standup\" between Saturday, 05/09/26 and Sunday, 05/17/26"),
        "{text}"
    );
    // `[` twice: the 12th, then none before it.
    run(&mut client, "org.journal.previous.entry", on_prompt.clone()).unwrap();
    let none = run(&mut client, "org.journal.previous.entry", on_prompt.clone()).unwrap();
    assert_eq!(none["message"], "No journal entry before this one");
    run(&mut client, "org.journal.read.entry", on_prompt.clone()).unwrap();
    assert_eq!(shown(&client).unwrap()["uri"], file_of("20260512"));

    // `j n` on a day to come: a TODO entry for it.
    run(&mut client, "org.calendar.today", on_prompt.clone()).unwrap();
    run(&mut client, "org.calendar.day.later", on_prompt.clone()).unwrap();
    run(&mut client, "org.journal.new.date.entry", on_prompt.clone()).unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.join("20260519")).unwrap(),
        "* Tuesday, 05/19/26\n** TODO \n<2026-05-19 Tue>"
    );
    assert_eq!(run(&mut client, "org.journal.mark.entries", on_prompt.clone()), Ok(Value::Null));
    // Off the calendar there is no day.
    let elsewhere = json!({ "textDocument": { "uri": notes }, "position": { "line": 1, "character": 0 } });
    assert_eq!(run(&mut client, "org.journal.read.entry", elsewhere.clone()), Err("Not on a date!".to_string()));
    assert_eq!(run(&mut client, "org.calendar.cancel", on_prompt.clone()), Ok(json!({ "close": PROMPT })));

    // With `C-u`, today; without a timestamp on the line, today too.
    let today = json!({ "textDocument": { "uri": notes }, "position": { "line": 0, "character": 2 }, "count": 4 });
    run(&mut client, "org.goto.calendar", today).unwrap();
    run(&mut client, "org.journal.previous.entry", on_prompt.clone()).unwrap();
    run(&mut client, "org.journal.read.entry", on_prompt.clone()).unwrap();
    assert_eq!(shown(&client).unwrap()["uri"], file_of("20260515"));
    client.shutdown();

    // Follow mode: `]` shows the entry of the day it goes to, and says
    // nothing.
    let mut options = clock();
    options["org_journal_enabled"] = json!(true);
    options["org_journal_dir"] = json!(directory.display().to_string());
    options["org_journal_follow_mode"] = json!(true);
    let mut client = Client::with_date_prompt(options);
    run(&mut client, "org.goto.calendar", json!({})).unwrap();
    let moved = run(&mut client, "org.journal.next.entry", on_prompt.clone()).unwrap();
    assert_eq!(moved, Value::Null);
    let show = shown(&client).expect("the entry");
    assert_eq!(show["uri"], file_of("20260519"));
    assert_eq!(show["takeFocus"], false);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// org-roam's editing of the node at the cursor, and `roam:` links:
/// followed, turned into `id:` links on saving, and completed.
#[test]
fn edits_roam_nodes_and_links() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-edit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = ":PROPERTIES:\n:ID:       a-id\n:END:\n#+title: A note\n\nSee [[roam:B note]] and [[roam:Nobody]].\n";
    let b = "* B note :work:\n:PROPERTIES:\n:ID:       b-id\n:ROAM_ALIASES: Bee\n:END:\nText.\n";
    std::fs::write(root.join("a.org"), a).unwrap();
    std::fs::write(root.join("b.org"), b).unwrap();
    let a_uri = format!("file://{}", root.join("a.org").display());
    let b_uri = format!("file://{}", root.join("b.org").display());
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    options["org_roam_completion_everywhere"] = json!(true);
    let mut client = Client::editor(options, None);
    client.open(&a_uri, a);
    client.open(&b_uri, b);
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        client.notifications.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let at = |uri: &str, line: u32, character: u32| json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } });
    let edited = |client: &Client, text: &str| {
        let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
        apply(text, &edits_of(edit).1)
    };

    // An alias: asked for first, then put in the node's drawer.
    let asked = run(&mut client, "org.roam.alias.add", &at(&b_uri, 5, 0)).unwrap();
    assert_eq!(asked["input"]["prompt"], "Alias");
    let mut answer = at(&b_uri, 5, 0);
    answer["step"] = json!("value");
    answer["input"] = json!("Busy bee");
    run(&mut client, "org.roam.alias.add", &answer).unwrap();
    assert_eq!(edited(&client, b), b.replace(":ROAM_ALIASES: Bee", ":ROAM_ALIASES: \"Busy bee\" Bee"));

    // Removing one: the aliases offered, then the one picked taken out,
    // and the property with the last one.
    let asked = run(&mut client, "org.roam.alias.remove", &at(&b_uri, 5, 0)).unwrap();
    assert_eq!(asked["input"]["completions"], json!(["Bee"]));
    let mut answer = at(&b_uri, 5, 0);
    answer["step"] = json!("value");
    answer["input"] = json!("Bee");
    let said = run(&mut client, "org.roam.alias.remove", &answer).unwrap();
    assert_eq!(said, json!({ "message": "Property \"ROAM_ALIASES\" deleted" }));
    assert_eq!(edited(&client, b), b.replace(":ROAM_ALIASES: Bee\n", ""));

    // Tags: of the file's node in `#+filetags:`, from those of the nodes.
    let asked = run(&mut client, "org.roam.tag.add", &at(&a_uri, 5, 0)).unwrap();
    assert_eq!(asked["input"]["completions"], json!(["work"]));
    assert_eq!(asked["input"]["separator"], ":");
    let mut answer = at(&a_uri, 5, 0);
    answer["step"] = json!("value");
    answer["input"] = json!("work:idea");
    run(&mut client, "org.roam.tag.add", &answer).unwrap();
    assert_eq!(edited(&client, a), a.replace("#+title: A note\n", "#+title: A note\n#+filetags: :work:idea:\n"));
    let refused = run(&mut client, "org.roam.tag.remove", &at(&a_uri, 5, 0));
    assert_eq!(refused, Err("No tag to remove".to_string()));
    let outside = "* Plain\nNo node here.\n";
    let plain_uri = format!("file://{}", root.join("plain.org").display());
    client.open(&plain_uri, outside);
    let refused = run(&mut client, "org.roam.alias.remove", &at(&plain_uri, 1, 0));
    assert_eq!(refused, Err("No node at point".to_string()));

    // Completing a `roam:` link: the titles and aliases, which become an
    // `id:` link to their node.
    let completed = client
        .request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": a_uri }, "position": { "line": 5, "character": 15 } }),
        )
        .unwrap();
    let items = completed.as_array().unwrap();
    // The link's `]]` stays: the edit ends before it.
    let bee = items.iter().find(|item| item["label"] == "Bee").expect("the alias");
    assert_eq!(bee["textEdit"]["newText"], "id:b-id][Bee");
    assert_eq!(bee["textEdit"]["range"]["start"], json!({ "line": 5, "character": 6 }));
    assert_eq!(bee["textEdit"]["range"]["end"], json!({ "line": 5, "character": 17 }));
    assert_eq!(bee["filterText"], "roam:Bee");
    assert!(bee.get("additionalTextEdits").is_none_or(Value::is_null));
    // Anywhere else, for the word at the cursor.
    let completed = client
        .request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": a_uri }, "position": { "line": 5, "character": 2 } }),
        )
        .unwrap();
    let items = completed.as_array().unwrap();
    let note = items.iter().find(|item| item["label"] == "B note").expect("a title");
    assert_eq!(note["textEdit"]["newText"], "[[id:b-id][B note]]");
    assert_eq!(note["textEdit"]["range"]["start"], json!({ "line": 5, "character": 0 }));
    // An `id:` link, by the title too.
    let typed = "#+title: C\n\nSee [[id:Be\n";
    let c_uri = format!("file://{}", root.join("c.org").display());
    client.open(&c_uri, typed);
    let completed = client
        .request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": c_uri }, "position": { "line": 2, "character": 11 } }),
        )
        .unwrap();
    let items = completed.as_array().unwrap();
    let bee = items.iter().find(|item| item["label"] == "Bee").expect("the alias");
    assert_eq!(bee["textEdit"]["newText"], "id:b-id][Bee]]");
    assert_eq!(bee["textEdit"]["range"]["start"], json!({ "line": 2, "character": 6 }));
    assert_eq!(bee["textEdit"]["range"]["end"], json!({ "line": 2, "character": 11 }));
    assert_eq!(bee["filterText"], "id:Bee");
    // Between the `[[` and `]]` a closing pair typed: the `]]` is kept.
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": c_uri, "version": 2 }, "contentChanges": [{ "text": "#+title: C\n\nSee [[]] too.\n" }] }),
    );
    let completed = client
        .request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": c_uri }, "position": { "line": 2, "character": 6 } }),
        )
        .unwrap();
    let items = completed.as_array().unwrap();
    let bee = items.iter().find(|item| item["label"] == "Bee").expect("the alias");
    assert_eq!(bee["textEdit"]["newText"], "id:b-id][Bee");
    assert_eq!(bee["textEdit"]["range"]["start"], json!({ "line": 2, "character": 6 }));
    assert_eq!(bee["textEdit"]["range"]["end"], json!({ "line": 2, "character": 6 }));
    assert_eq!(bee["filterText"], "Bee");

    // Saving turns the `roam:` links to nodes into `id:` links.
    let edits = client
        .request("textDocument/willSaveWaitUntil", json!({ "textDocument": { "uri": a_uri }, "reason": 1 }))
        .unwrap();
    assert_eq!(apply(a, edits.as_array().unwrap()), a.replace("[[roam:B note]]", "[[id:b-id][B note]]"));

    // Following one visits its node, the link replaced first; one to no
    // node makes the node.
    run(&mut client, "org.open", &at(&a_uri, 5, 8)).unwrap();
    assert_eq!(edited(&client, a), a.replace("[[roam:B note]]", "[[id:b-id][B note]]"));
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the node");
    assert_eq!(show.params["uri"], b_uri);
    run(&mut client, "org.open", &at(&a_uri, 5, 30)).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("a capture");
    assert!(show.params["uri"].as_str().unwrap().ends_with("-nobody.org"), "{}", show.params["uri"]);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// The org-roam buffer: shown for the node at the cursor, following the
/// cursor to another node while it shows, hidden again; a dedicated one
/// for a node read.
#[test]
fn shows_the_org_roam_buffer() {
    let root = std::env::temp_dir().join(format!("org-lsp-roam-buffer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = ":PROPERTIES:\n:ID:       a-id\n:END:\n#+title: A note\n\nText.\n";
    let b = "#+title: B\n* Heading\n:PROPERTIES:\n:ID:       b-id\n:END:\nSee [[id:a-id][A]] here.\n# hidden\nMore.\n";
    std::fs::write(root.join("a.org"), a).unwrap();
    std::fs::write(root.join("b.org"), b).unwrap();
    let a_uri = format!("file://{}", root.join("a.org").display());
    let b_uri = format!("file://{}", root.join("b.org").display());
    let mut options = clock();
    options["org_roam_enabled"] = json!(true);
    options["org_roam_directory"] = json!(root.display().to_string());
    let mut client = Client::editor(options, None);
    client.open(&a_uri, a);
    client.open(&b_uri, b);
    let run = |client: &mut Client, command: &str, context: &Value| {
        client.received.clear();
        client.notifications.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    let at =
        |uri: &str, line: u32| json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 0 } });

    run(&mut client, "org.roam.buffer.toggle", &at(&a_uri, 5)).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    assert_eq!(show.params["takeFocus"], false);
    let buffer = show.params["uri"].as_str().unwrap().to_string();
    assert!(buffer.ends_with("/org-roam-buffer.org"), "{buffer}");
    let text = std::fs::read_to_string(buffer.strip_prefix("file://").unwrap()).unwrap();
    let b_path = root.join("b.org").display().to_string();
    assert_eq!(
        text,
        format!("#+title: A note\n\n* Backlinks (1)\n** [[file:{b_path}::6][Heading]] (Heading)\nSee [[id:a-id][A]] here.\nMore.\n")
    );
    client.open(&buffer, &text);

    // The cursor in another node: the buffer follows it, and is saved.
    client.received.clear();
    client.notifications.clear();
    client.notify("org-lsp/cursor", at(&b_uri, 6));
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the new text");
    assert_eq!(edits_of(edit).0, buffer);
    assert_eq!(apply(&text, &edits_of(edit).1), "#+title: Heading\n");
    assert!(
        client.notifications.iter().any(|notification| notification.method == "org-lsp/save"),
        "{:?}",
        methods(&client.received)
    );

    // Shown, the command hides it.
    let mut shown = at(&a_uri, 5);
    shown["visible"] = json!(true);
    let closed = run(&mut client, "org.roam.buffer.toggle", &shown).unwrap();
    assert_eq!(closed, json!({ "close": buffer }));

    // The cursor moved before the editor tells that the buffer is open: the
    // buffer follows once it is.
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": buffer } }));
    run(&mut client, "org.roam.buffer.toggle", &at(&a_uri, 5)).unwrap();
    client.received.clear();
    client.notify("org-lsp/cursor", at(&b_uri, 6));
    client.open(&buffer, &text);
    client.settle();
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the new text");
    assert_eq!(apply(&text, &edits_of(edit).1), "#+title: Heading\n");
    client.notify("textDocument/didClose", json!({ "textDocument": { "uri": buffer } }));

    // A dedicated buffer, for a node read.
    let asked = run(&mut client, "org.roam.buffer.dedicated", &at(&b_uri, 0)).unwrap();
    assert_eq!(asked["input"]["prompt"], "Node");
    let mut answer = at(&b_uri, 0);
    answer["step"] = json!("node");
    answer["input"] = json!("A note");
    run(&mut client, "org.roam.buffer.dedicated", &answer).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the buffer");
    assert!(show.params["uri"].as_str().unwrap().ends_with("/org-roam-buffer-a_note.org"), "{}", show.params["uri"]);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A journal file the carryover leaves empty is deleted
/// (`org_journal_carryover_delete_empty_journal`); when the editor has it
/// open, it is emptied there too, as Emacs kills its buffer.
#[test]
fn empties_an_open_journal_file_the_carryover_deletes() {
    let root = std::env::temp_dir().join(format!("org-lsp-journal-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let directory = root.join("journal");
    std::fs::create_dir_all(&directory).unwrap();
    let mut options = clock();
    options["org_journal_enabled"] = json!(true);
    options["org_journal_dir"] = json!(directory.display().to_string());
    options["org_journal_carryover_delete_empty_journal"] = json!("always");
    let mut client = Client::editor(options, None);
    let friday = "* Friday, 05/15/26\n** TODO call Bob\n";
    std::fs::write(directory.join("20260515"), friday).unwrap();
    let friday_uri = format!("file://{}", directory.join("20260515").display());
    client.open(&friday_uri, friday);
    client.received.clear();
    client
        .request("workspace/executeCommand", json!({ "command": "org.journal.new.entry", "arguments": [{}] }))
        .unwrap();
    client.settle();
    assert!(!directory.join("20260515").exists());
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (file, edits) = edits_of(edit);
    assert_eq!(file, friday_uri);
    assert_eq!(apply(friday, &edits), "");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// org-journal: a new entry asks for the directory first; the TODO of the
/// day before moves to today's file, which is written, while the file it
/// leaves is open and gets an edit; today's file is shown at the new
/// entry, its headlines folded as org-journal folds them. The commands
/// move between entries, make one for a day picked, and give the agenda
/// the files of today and the days to come.
#[test]
fn writes_journal_entries() {
    let root = std::env::temp_dir().join(format!("org-lsp-journal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let directory = root.join("journal");
    let mut options = clock();
    options["org_journal_enabled"] = json!(true);
    options["org_journal_dir"] = json!(directory.display().to_string());
    options["org_journal_enable_agenda_integration"] = json!(true);
    options["org_agenda_files"] = json!([root.join("notes.org").display().to_string()]);
    std::fs::write(root.join("notes.org"), "* TODO Notes\n").unwrap();
    let mut client = Client::editor(options, None);
    let run = |client: &mut Client, command: &str, argument: Value| {
        client.received.clear();
        client.notifications.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [argument] }));
        client.settle();
        result
    };
    // The directory is made once asked.
    let asked = run(&mut client, "org.journal.new.entry", json!({})).unwrap();
    let prompt = asked["input"]["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("Journal directory ") && prompt.ends_with("doesn't exists. Create it? "), "{prompt}");
    assert_eq!(asked["input"]["context"], json!({ "step": "directory" }));
    let refused = run(&mut client, "org.journal.new.entry", json!({ "step": "directory", "input": "n" }));
    assert_eq!(refused, Err("A journal directory is necessary to use org-journal".to_string()));
    assert!(!directory.exists());
    std::fs::create_dir_all(&directory).unwrap();
    let friday = "* Friday, 05/15/26\n** 09:00 standup\nnotes\n** TODO call Bob\n";
    std::fs::write(directory.join("20260515"), friday).unwrap();
    let friday_uri = format!("file://{}", directory.join("20260515").display());
    client.open(&friday_uri, friday);
    let today_uri = format!("file://{}", directory.join("20260518").display());

    // Today's entry, with the TODO carried over.
    run(&mut client, "org.journal.new.entry", json!({})).unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.join("20260518")).unwrap(),
        "* Monday, 05/18/26\n** TODO call Bob\n** 10:30 "
    );
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (file, edits) = edits_of(edit);
    assert_eq!(file, friday_uri);
    assert_eq!(apply(friday, &edits), "* Friday, 05/15/26\n** 09:00 standup\nnotes\n");
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("today's file");
    assert_eq!(show.params["uri"], today_uri);
    assert_eq!(show.params["selection"]["start"], json!({ "line": 2, "character": 9 }));
    // In another window, as `org-journal-find-file-fn` shows it.
    assert_eq!(show.params["orgOtherWindow"], true);
    let folds = client.notifications.iter().find(|notification| notification.method == "org-lsp/folds").expect("folds");
    assert_eq!(folds.params["uri"], today_uri);
    assert_eq!(folds.params["close"], json!([]));
    assert_eq!(folds.params["open"].as_array().unwrap().len(), 1, "{}", folds.params);

    // Back to Friday's entry, all of it showing (`outline-show-subtree`).
    let today = std::fs::read_to_string(directory.join("20260518")).unwrap();
    client.open(&today_uri, &today);
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": friday_uri, "version": 2 }, "contentChanges": [{ "text": apply(friday, &edits) }] }),
    );
    let at_today = json!({ "textDocument": { "uri": today_uri }, "position": { "line": 2, "character": 0 } });
    run(&mut client, "org.journal.previous.entry", at_today.clone()).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("Friday");
    assert_eq!(show.params["uri"], friday_uri);
    // `org-journal--open-entry` visits the file in the same window.
    assert_eq!(show.params.get("orgOtherWindow"), None);
    assert_eq!(show.params["selection"]["start"], json!({ "line": 0, "character": 0 }));
    let folds = client.notifications.iter().find(|notification| notification.method == "org-lsp/folds").expect("folds");
    assert_eq!(folds.params["close"], json!([]));
    assert_eq!(folds.params["open"].as_array().unwrap().len(), 2, "{}", folds.params);
    let nothing = run(&mut client, "org.journal.next.entry", at_today).unwrap();
    assert_eq!(nothing["message"], "No journal entry after this one");

    // A day to come: a TODO for it, without a time.
    run(&mut client, "org.journal.new.date.entry", json!({ "input": "2026-05-20" })).unwrap();
    assert_eq!(
        std::fs::read_to_string(directory.join("20260520")).unwrap(),
        "* Wednesday, 05/20/26\n** TODO \n<2026-05-20 Wed>"
    );

    // The agenda's TODO list: the other files, then the journal's of
    // today and after, the last first.
    client.command("org.agenda.todos", VIEW, 0);
    let view = client.show_view();
    let lines: Vec<&str> = view.lines().filter(|line| line.starts_with("  ")).collect();
    assert_eq!(lines.len(), 3, "{view}");
    assert!(lines[0].contains("Notes"), "{view}");
    assert!(lines[1].starts_with("  20260520:"), "{view}");
    assert!(lines[2].contains("call Bob"), "{view}");

    // A search: the string, then the first and the last day, each answer
    // carried in the context of the next question.
    let asked = run(&mut client, "org.journal.search", json!({})).unwrap();
    assert_eq!(asked["input"]["kind"], "text");
    assert_eq!(asked["input"]["prompt"], "Enter a string to search for");
    let mut context = asked["input"]["context"].clone();
    context["input"] = json!("bob");
    let asked = run(&mut client, "org.journal.search", context).unwrap();
    assert_eq!(asked["input"]["kind"], "date");
    assert_eq!(asked["input"]["prompt"], "Enter the search start");
    let mut context = asked["input"]["context"].clone();
    context["input"] = json!("2026-05-01");
    let asked = run(&mut client, "org.journal.search", context).unwrap();
    assert_eq!(asked["input"]["prompt"], "Enter the search end");
    let mut context = asked["input"]["context"].clone();
    context["input"] = json!("2026-05-31");
    run(&mut client, "org.journal.search", context).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the results");
    let results = show.params["uri"].as_str().unwrap().trim_start_matches("file://").to_string();
    assert!(results.ends_with("/org-journal-search.org"), "{results}");
    assert_eq!(
        std::fs::read_to_string(&results).unwrap(),
        format!(
            "Search results for \"bob\" between Thursday, 04/30/26 and Sunday, 05/31/26: \n\n\
             [[file:{}::2][Monday, 05/18/26]]  ** TODO call Bob\n",
            directory.join("20260518").display()
        )
    );
    // With `C-u`, every day, without asking for them.
    run(&mut client, "org.journal.search", json!({ "input": "nothing like it", "count": 4 })).unwrap_err();

    // The entries to come with a date, and one of them moved to another day.
    run(&mut client, "org.journal.schedule.view", json!({})).unwrap();
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the schedule");
    let schedule = show.params["uri"].as_str().unwrap().trim_start_matches("file://").to_string();
    assert_eq!(
        std::fs::read_to_string(&schedule).unwrap(),
        "#+TITLE: Org-Journal Schedule\n\n* Wednesday, 05/20/26\n** TODO \n<2026-05-20 Wed>\n"
    );
    let wednesday_uri = format!("file://{}", directory.join("20260520").display());
    let at_wednesday = json!({ "textDocument": { "uri": wednesday_uri }, "position": { "line": 1, "character": 0 } });
    let asked = run(&mut client, "org.journal.reschedule", at_wednesday.clone()).unwrap();
    assert_eq!(asked["input"]["kind"], "date");
    let mut context = at_wednesday;
    context["input"] = json!("2026-05-22");
    run(&mut client, "org.journal.reschedule", context).unwrap();
    assert_eq!(std::fs::read_to_string(directory.join("20260520")).unwrap(), "* Wednesday, 05/20/26\n");
    assert_eq!(
        std::fs::read_to_string(directory.join("20260522")).unwrap(),
        "* Friday, 05/22/26\n** TODO \n<2026-05-22 Fri>"
    );
    let show = client.received.iter().find(|request| request.method == "window/showDocument").expect("the new day");
    assert!(show.params["uri"].as_str().unwrap().ends_with("/20260522"), "{}", show.params);
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// `org-clock-in-last`: the entry clocked last, not the first one with the
/// same title.
#[test]
fn clocks_in_last_on_the_entry_it_clocked() {
    let uri = "file:///org/review.org";
    let mut client = Client::editor(clock(), None);
    let mut text = "* Project A\n** TODO Review\n* Project B\n** TODO Review\n".to_string();
    client.open(uri, &text);
    run_applying(&mut client, uri, &mut text, "org.clock.in", 3, json!({}));
    run_applying(&mut client, uri, &mut text, "org.clock.out", 3, json!({}));
    run_applying(&mut client, uri, &mut text, "org.clock.in.last", 0, json!({}));
    let second = text.find("* Project B").unwrap();
    assert!(!text[..second].contains("CLOCK"), "{text}");
    assert_eq!(text[second..].matches("CLOCK:").count(), 2, "{text}");
    client.shutdown();
}

/// `org-agenda-bulk-action` on entries with the same headline: each gets
/// the action, also when the one before grew.
#[test]
fn acts_on_marked_entries_with_the_same_headline() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/work.org";
    let mut work = "* TODO Review\n* TODO Review\n".to_string();
    client.open(uri, &work);
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.todos", json!({})).unwrap();
    client.show_view();
    run(&mut client, "org.agenda.bulk.mark.all", json!({})).unwrap();
    let asked = run(&mut client, "org.agenda.bulk.action", json!({ "step": "action", "input": "s" })).unwrap();
    let done = run(
        &mut client,
        "org.agenda.bulk.action",
        json!({ "step": "s", "input": "2026-05-20", "answers": asked["input"]["context"]["answers"] }),
    )
    .unwrap();
    assert_eq!(done["message"], "Acted on 2 entries");
    let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
    let (_, changes) = edits_of(edit);
    work = apply(&work, &changes);
    assert_eq!(work.matches("SCHEDULED: <2026-05-20 Wed>").count(), 2, "{work}");
    client.shutdown();
}

/// Scattering (`B S`) asks `read-number`'s question: 7 days by default,
/// said in the prompt, which an empty answer takes.
#[test]
fn scatters_over_seven_days_by_default() {
    let mut client = Client::editor(clock(), None);
    let uri = "file:///org/work.org";
    client.open(uri, "* TODO Review\n* TODO Write\n");
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.todos", json!({})).unwrap();
    client.show_view();
    run(&mut client, "org.agenda.bulk.mark.all", json!({})).unwrap();
    let asked = run(&mut client, "org.agenda.bulk.action", json!({ "step": "action", "input": "S" })).unwrap();
    assert_eq!(asked["input"]["prompt"], "Scatter tasks across how many days (default 7)", "{asked}");
    assert_eq!(asked["input"]["value"], "", "{asked}");
    let done = run(
        &mut client,
        "org.agenda.bulk.action",
        json!({ "step": "S", "input": "", "answers": asked["input"]["context"]["answers"] }),
    )
    .unwrap();
    assert_eq!(done["message"], "Acted on 2 entries");
    client.shutdown();
}

/// With `org_agenda_persistent_marks`, the marks stay on their entries
/// once the editor has applied the bulk action, so a second one acts on
/// all of them, two with the same headline included.
#[test]
fn keeps_bulk_marks_on_their_entries() {
    let mut options = clock();
    options["org_agenda_persistent_marks"] = json!(true);
    let mut client = Client::editor(options, None);
    let uri = "file:///org/work.org";
    let mut work = "* TODO Review\n* TODO Review\n* TODO Gamma\n".to_string();
    client.open(uri, &work);
    let run = |client: &mut Client, command: &str, extra: Value| {
        let mut context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": 0, "character": 0 } });
        for (key, value) in extra.as_object().into_iter().flatten() {
            context[key] = value.clone();
        }
        client.received.clear();
        let result = client.request("workspace/executeCommand", json!({ "command": command, "arguments": [context] }));
        client.settle();
        result
    };
    run(&mut client, "org.agenda.todos", json!({})).unwrap();
    client.show_view();
    run(&mut client, "org.agenda.bulk.mark.all", json!({})).unwrap();
    for (version, (key, date)) in [("s", "2026-05-20"), ("d", "2026-05-22")].into_iter().enumerate() {
        let asked = run(&mut client, "org.agenda.bulk.action", json!({ "step": "action", "input": key })).unwrap();
        let done = run(
            &mut client,
            "org.agenda.bulk.action",
            json!({ "step": key, "input": date, "answers": asked["input"]["context"]["answers"] }),
        )
        .unwrap();
        assert_eq!(done["message"], "Acted on 3 entries (kept marked)");
        let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
        let (_, changes) = edits_of(edit);
        work = apply(&work, &changes);
        client.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": uri, "version": version + 2 }, "contentChanges": [{ "text": work }] }),
        );
        client.settle();
        client.show_view();
    }
    assert_eq!(work.matches("SCHEDULED: <2026-05-20 Wed>").count(), 3, "{work}");
    assert_eq!(work.matches("DEADLINE: <2026-05-22 Fri>").count(), 3, "{work}");
    client.shutdown();

    // An action that rewrites headlines next to each other, the editor
    // sending its edits back as they are and as the whole text.
    for whole in [false, true] {
        let mut options = clock();
        options["org_agenda_persistent_marks"] = json!(true);
        let mut client = Client::editor(options, None);
        let mut work = "#+TODO: TODO NEXT | DONE\n* TODO Alpha\n* TODO Beta\n* TODO Gamma\n".to_string();
        client.open(uri, &work);
        run(&mut client, "org.agenda.todos", json!({})).unwrap();
        client.show_view();
        run(&mut client, "org.agenda.bulk.mark.all", json!({})).unwrap();
        let asked = run(&mut client, "org.agenda.bulk.action", json!({ "step": "action", "input": "t" })).unwrap();
        let mut context = asked["input"]["context"].clone();
        context["input"] = json!("NEXT");
        let done = run(&mut client, "org.agenda.bulk.action", context).unwrap();
        assert_eq!(done["message"], "Acted on 3 entries (kept marked)");
        let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("an edit");
        let (_, changes) = edits_of(edit);
        assert_eq!(changes.len(), 3, "{changes:?}");
        work = apply(&work, &changes);
        assert_eq!(work, "#+TODO: TODO NEXT | DONE\n* NEXT Alpha\n* NEXT Beta\n* NEXT Gamma\n");
        let content: Vec<Value> = if whole {
            vec![json!({ "text": work })]
        } else {
            changes.iter().rev().map(|change| json!({ "range": change["range"], "text": change["newText"] })).collect()
        };
        client.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": uri, "version": 2 }, "contentChanges": content }),
        );
        client.settle();
        client.show_view();
        let asked = run(&mut client, "org.agenda.bulk.action", json!({ "step": "action", "input": "s" })).unwrap();
        let done = run(
            &mut client,
            "org.agenda.bulk.action",
            json!({ "step": "s", "input": "2026-05-20", "answers": asked["input"]["context"]["answers"] }),
        )
        .unwrap();
        assert_eq!(done["message"], "Acted on 3 entries (kept marked)", "whole text: {whole}");
        client.shutdown();
    }
}

/// A capture with `:clock-in :clock-keep` refiled to another file: the
/// clock runs there, and clocking out finds it.
#[test]
fn keeps_the_capture_clock_where_it_was_refiled() {
    let (notes, other) = ("file:///org/notes.org", "file:///org/other.org");
    let mut options = clock();
    options["org_capture_templates"] = json!([{ "key": "m", "description": "Meeting",
        "target": ["file+headline", "/org/notes.org", "Inbox"], "template": "* Meeting",
        "clock_in": true, "clock_keep": true }]);
    options["org_refile_targets"] = json!([{ "files": "agenda", "level": 1 }]);
    let mut client = Client::editor(options, None);
    let mut texts = vec![(notes, "* Inbox\n".to_string()), (other, "* Elsewhere\n".to_string())];
    for (uri, text) in &texts {
        client.open(uri, text);
    }
    // The editor applies every file's edits and says so.
    let apply_all = |client: &mut Client, texts: &mut Vec<(&str, String)>| {
        for request in std::mem::take(&mut client.received) {
            if request.method != "workspace/applyEdit" {
                continue;
            }
            for change in request.params["edit"]["documentChanges"].as_array().unwrap() {
                let uri = change["textDocument"]["uri"].as_str().unwrap();
                let Some((_, text)) = texts.iter_mut().find(|(known, _)| *known == uri) else { continue };
                *text = apply(text, change["edits"].as_array().unwrap());
                client.file_version += 1;
                client.notify(
                    "textDocument/didChange",
                    json!({ "textDocument": { "uri": uri, "version": client.file_version },
                            "contentChanges": [{ "text": text.clone() }] }),
                );
            }
        }
        client.settle();
    };
    let context = json!({ "textDocument": { "uri": notes }, "position": { "line": 0, "character": 0 }, "input": "m" });
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] })).unwrap();
    client.settle();
    let buffer =
        client.received.iter().find(|request| request.method == "window/showDocument").unwrap().params["uri"].clone();
    client.received.clear();
    let context =
        json!({ "textDocument": { "uri": buffer }, "position": { "line": 0, "character": 0 }, "input": "Elsewhere" });
    client
        .request("workspace/executeCommand", json!({ "command": "org.capture.refile", "arguments": [context] }))
        .unwrap();
    client.settle();
    apply_all(&mut client, &mut texts);
    assert!(texts[1].1.contains("** Meeting\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]\n"), "{}", texts[1].1);
    client.notify("org-lsp/setClock", json!({ "today": "2026-05-18", "now": "10:45" }));
    let context = json!({ "textDocument": { "uri": other }, "position": { "line": 0, "character": 0 } });
    let result =
        client.request("workspace/executeCommand", json!({ "command": "org.clock.out", "arguments": [context] }));
    client.settle();
    assert!(result.is_ok(), "{result:?}");
    apply_all(&mut client, &mut texts);
    assert!(texts[1].1.contains("CLOCK: [2026-05-18 Mon 10:30]--[2026-05-18 Mon 10:45] =>  0:15"), "{}", texts[1].1);
    client.shutdown();
}

/// `org-capture-kill` with `:clock-in :clock-resume`: the clock the
/// capture stopped runs again.
#[test]
fn resumes_the_clock_when_a_capture_is_aborted() {
    let uri = "file:///org/notes.org";
    let mut options = clock();
    options["org_capture_templates"] = json!([{ "key": "m", "description": "Meeting",
        "target": ["file+headline", "/org/notes.org", "Inbox"], "template": "* Meeting",
        "clock_in": true, "clock_resume": true }]);
    let mut client = Client::editor(options, None);
    let mut text = "* Work\n* Inbox\n".to_string();
    client.open(uri, &text);
    run_applying(&mut client, uri, &mut text, "org.clock.in", 0, json!({}));
    client.notify("org-lsp/setClock", json!({ "today": "2026-05-18", "now": "10:40" }));
    client.received.clear();
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "input": "m" });
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] })).unwrap();
    client.settle();
    let buffer =
        client.received.iter().find(|request| request.method == "window/showDocument").unwrap().params["uri"].clone();
    apply_received(&mut client, uri, &mut text);
    assert!(!text.contains("CLOCK: [2026-05-18 Mon 10:30]\n"), "the capture stopped the clock: {text}");
    run_applying(&mut client, uri, &mut text, "org.capture.abort", 0, json!({ "textDocument": { "uri": buffer } }));
    assert!(text.contains("CLOCK: [2026-05-18 Mon 10:40]\n"), "the clock runs again: {text}");
    assert!(!text.contains("Meeting"), "{text}");
    client.shutdown();
}

/// A capture whose target changed meanwhile: the clock and the jump go to
/// the captured entry where it is now.
#[test]
fn clocks_the_captured_entry_where_it_went() {
    let uri = "file:///org/notes.org";
    let mut options = clock();
    options["org_capture_templates"] = json!([{ "key": "m", "description": "Meeting",
        "target": ["file+headline", "/org/notes.org", "Inbox"], "template": "* Meeting",
        "clock_in": true, "jump_to_captured": true }]);
    let mut client = Client::editor(options, None);
    let mut text = "* Inbox\n* Other\n".to_string();
    client.open(uri, &text);
    client.received.clear();
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "input": "m" });
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] })).unwrap();
    client.settle();
    let buffer =
        client.received.iter().find(|request| request.method == "window/showDocument").unwrap().params["uri"].clone();
    // Meanwhile, two headlines go in at the top.
    text = format!("* Added one\n* Added two\n{text}");
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    run_applying(&mut client, uri, &mut text, "org.capture.finish", 0, json!({ "textDocument": { "uri": buffer } }));
    assert!(text.starts_with("* Added one\n* Added two\n* Inbox\n** Meeting\n:LOGBOOK:\nCLOCK:"), "{text}");
    client.shutdown();
}

/// `org-agenda-date-later` on a line whose entry was edited and not saved
/// since the agenda was built: the line's own timestamp changes.
#[test]
fn shifts_the_line_timestamp_after_an_unsaved_edit() {
    let uri = "file:///org/work.org";
    let mut client = Client::editor(clock(), None);
    let mut text = "* Meeting\nNotes that got much longer\n<2026-05-19 Tue>\n<2026-05-25 Mon>\n".to_string();
    client.open(uri, &text);
    client.command("org.agenda.list", VIEW, 0);
    let view = client.show_view();
    let line = view.lines().position(|line| line.contains("Meeting")).unwrap() as u32;
    // The body gets shorter, unsaved.
    text = text.replace("Notes that got much longer", "Notes");
    client.file_version += 1;
    client.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri, "version": client.file_version }, "contentChanges": [{ "text": text }] }),
    );
    client.settle();
    client.received.clear();
    let context = json!({ "textDocument": { "uri": VIEW }, "position": { "line": line, "character": 0 } });
    client.request("workspace/executeCommand", json!({ "command": "org.date.later", "arguments": [context] })).unwrap();
    client.settle();
    apply_received(&mut client, uri, &mut text);
    assert_eq!(text, "* Meeting\nNotes\n<2026-05-20 Wed>\n<2026-05-25 Mon>\n");
    client.shutdown();
}

/// `org-capture-refile` with `:clock-in`: the entry is filed with its clock,
/// then refiled.
#[test]
fn refiles_a_capture_with_its_clock() {
    let uri = "file:///org/notes.org";
    let mut options = clock();
    options["org_capture_templates"] = json!([{ "key": "m", "description": "Meeting",
        "target": ["file+headline", "/org/notes.org", "Inbox"], "template": "* Meeting", "clock_in": true }]);
    let mut client = Client::editor(options, None);
    let mut text = "* Inbox\n* Other\n".to_string();
    client.open(uri, &text);
    client.received.clear();
    let context = json!({ "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 }, "input": "m" });
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [context] })).unwrap();
    client.settle();
    let buffer =
        client.received.iter().find(|request| request.method == "window/showDocument").unwrap().params["uri"].clone();
    run_applying(
        &mut client,
        uri,
        &mut text,
        "org.capture.refile",
        0,
        json!({ "textDocument": { "uri": buffer }, "input": "Other" }),
    );
    assert!(text.starts_with("* Inbox\n* Other\n** Meeting\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 10:30]--"), "{text}");
    client.shutdown();
}

/// `org-clock-persist`: the clock Emacs's `org-clock-save.el` kept runs
/// again once the question is answered, in a file that is not an agenda
/// file, and the history comes back; when the server stops, the file is
/// written again in Emacs's form.
#[test]
fn keeps_the_clock_between_sessions() {
    let root = std::env::temp_dir().join(format!("org-lsp-clock-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let work = root.join("work.org");
    std::fs::write(&work, "* TODO Write\n:LOGBOOK:\nCLOCK: [2026-05-18 Mon 09:00]\n:END:\n* Other\n").unwrap();
    let save = root.join("org-clock-save.el");
    let name = work.to_string_lossy().to_string();
    std::fs::write(
        &save,
        format!(
            ";; org-clock-save.el - box at <2026-05-17 Sun 18:00>  -*- lexical-binding: t; -*-\n\
             (setq org-clock-stored-resume-clock '({name:?} . 53))\n\
             (setq org-clock-stored-history '(({name:?} . 1) ({name:?} . 60)))\n"
        ),
    )
    .unwrap();
    let mut options = clock();
    options["org_clock_persist"] = json!(true);
    options["org_clock_persist_file"] = json!(save.to_string_lossy());
    let mut client = Client::editor(options, None);
    client.choice = Some("Yes".to_string());
    client.settle();
    let asked = client.received.iter().find(|request| request.method == "window/showMessageRequest");
    assert_eq!(asked.expect("a question").params["message"], "Resume clock (Write)?");
    let status = client.notifications.iter().rev().find(|notification| notification.method == "org-lsp/clock");
    assert_eq!(status.expect("the clock runs").params["text"], "[1:30] (Write)");
    client.shutdown();
    let written = std::fs::read_to_string(&save).unwrap();
    let lines: Vec<&str> = written.lines().collect();
    assert!(lines[0].starts_with(";; org-clock-save.el - "), "{written}");
    assert!(lines[0].ends_with(" at <2026-05-18 Mon 10:30>  -*- lexical-binding: t; -*-"), "{written}");
    assert_eq!(
        &lines[1..],
        [
            format!("(setq org-clock-stored-resume-clock '({name:?} . 53))"),
            format!("(setq org-clock-stored-history '(({name:?} . 1) ({name:?} . 60)))"),
        ]
    );
    // Written beside it and renamed over it: nothing else is left there.
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["org-clock-save.el", "work.org"]);
    let _ = std::fs::remove_dir_all(&root);
}

/// `org-refile-active-region-within-subtree`: a selection that is not
/// whole subtrees is refiled too, its first line made a headline by Emacs
/// first, as Emacs's `org-refile` does it.
#[test]
fn refiles_a_region_within_a_subtree() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("refiles_a_region_within_a_subtree: no Emacs, skipped");
        return;
    }
    let root = std::env::temp_dir().join(format!("org-lsp-refile-region-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("a.org");
    let mut options = clock();
    options["org_refile_targets"] = json!([{ "files": "current", "maxlevel": 2 }]);
    options["org_refile_active_region_within_subtree"] = json!(true);
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    let mut client = Client::editor(options, None);
    let file = format!("file://{}", path.display());
    for (text, expected) in [
        ("* Target\n* A\nsome text\nmore\n* C\n", "* Target\n** some text\nmore\n* A\n* C\n"),
        ("* Target\n* A\n- one\n- [X] two\n* C\n", "* Target\n** one\n- [X] two\n* A\n* C\n"),
    ] {
        std::fs::write(&path, text).unwrap();
        client.open(&file, text);
        let range = json!({ "start": { "line": 2, "character": 0 }, "end": { "line": 4, "character": 0 } });
        let context = json!({
            "textDocument": { "uri": file }, "position": { "line": 4, "character": 0 }, "range": range, "input": "Target",
        });
        client.received.clear();
        let done =
            client.request("workspace/executeCommand", json!({ "command": "org.refile", "arguments": [context] }));
        client.settle();
        assert!(done.is_ok(), "{done:?}");
        let edit = client.received.iter().find(|request| request.method == "workspace/applyEdit").expect("the refile");
        assert_eq!(apply(text, &edits_of(edit).1), expected);
        client.notify("textDocument/didClose", json!({ "textDocument": { "uri": file } }));
    }
    client.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

/// `org_bibtex_autogen_keys`: the key of a new BibTeX entry is Emacs's
/// `bibtex-generate-autokey` of the entry, not asked for.
#[test]
fn bibtex_keys_come_from_emacs() {
    let found = std::process::Command::new("emacs").arg("--version").output().is_ok_and(|out| out.status.success());
    if !found {
        assert!(std::env::var_os("ORG_LSP_REQUIRE_EMACS").is_none(), "Emacs is required but not found");
        eprintln!("bibtex_keys_come_from_emacs: no Emacs, skipped");
        return;
    }
    let mut options = clock();
    if let Ok(dir) = std::env::var("ORG_LISP_DIR") {
        options["emacs_config"] = json!(format!("(add-to-list 'load-path {dir:?})"));
    }
    options["org_bibtex_autogen_keys"] = json!(true);
    let mut client = Client::editor(options, None);
    let uri = "file:///org/refs.org";
    let text = "* a\n";
    client.open(uri, text);
    let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 } });
    let mut answers = ["article", "My Title", "Smith", "Journal", "2020"].into_iter();
    let mut asked = Vec::new();
    let result = loop {
        let result = client
            .request("workspace/executeCommand", json!({ "command": "org.bibtex.create", "arguments": [context] }))
            .unwrap();
        let Some(input) = result.get("input") else { break result };
        asked.push(input["prompt"].as_str().unwrap().to_string());
        context["replies"] = input["context"]["replies"].clone();
        context["input"] = json!(answers.next().expect("an answer"));
    };
    assert_eq!(asked, ["Type", "title", "author", "journal", "year"]);
    assert_eq!(
        apply(text, result["edits"].as_array().unwrap()),
        "* a\n* My Title\n:PROPERTIES:\n:TITLE:    My Title\n:BTYPE:    article\n:AUTHOR:   Smith\n\
         :JOURNAL:  Journal\n:YEAR:     2020\n:CUSTOM_ID: smith20:_my_title\n:END:\n"
    );
    // Without a year, Emacs makes no key.
    let mut context = json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 0 } });
    let mut answers = ["misc", "No year"].into_iter();
    let error = loop {
        match client
            .request("workspace/executeCommand", json!({ "command": "org.bibtex.create", "arguments": [context] }))
        {
            Ok(result) => {
                let input = result.get("input").expect("a question");
                context["replies"] = input["context"]["replies"].clone();
                context["input"] = json!(answers.next().expect("an answer"));
            }
            Err(error) => break error,
        }
    };
    // (Its quotes are curved or not as Emacs's locale has them.)
    assert!(error.starts_with("Year or date field ") && error.ends_with(" invalid"), "{error}");
    client.shutdown();
}

/// An `org-id-locations-file` that is not there.
const NO_ID_LOCATIONS: &str = "/nonexistent/org-lsp-test/.org-id-locations";

/// The servers of the tests keep what they leave for others (where they
/// listen for org-protocol URLs) in a state directory of their own, not
/// the user's.
fn private_state() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let state = std::env::temp_dir().join(format!("org-lsp-test-state-{}", std::process::id()));
        std::env::set_var("XDG_STATE_HOME", state);
    });
}

/// A client that does nothing with a command's result (Helix): the server
/// applies the edit a result carries, as for sorting, and leaves out the
/// agenda's /Save all Org files/, which it cannot do; a filter after a
/// change made from the agenda still filters the lines.
#[test]
fn a_plain_client_gets_the_edits_of_results_and_filters_after_changes() {
    let mut options = clock();
    options["show_document"] = json!(true);
    options["message_requests"] = json!(false);
    let root = std::env::temp_dir().join(format!("org-lsp-plain-results-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (a, b) = (root.join("a.org"), root.join("b.org"));
    let a_text = "* TODO Write report\nSCHEDULED: <2026-05-18 Mon 09:00>\n";
    let mut b_text = "* TODO Bee\nSCHEDULED: <2026-05-18 Mon>\n* Top\n** b\n** a\n".to_string();
    std::fs::write(&a, a_text).unwrap();
    std::fs::write(&b, &b_text).unwrap();
    options["org_agenda_files"] = json!([root.to_string_lossy()]);
    let capabilities = json!({
        "experimental": { "orgClient": false },
        "workspace": { "workspaceEdit": { "documentChanges": true } },
    });
    let mut client = Client::start(capabilities, options, None);
    let (a_uri, b_uri) = (format!("file://{}", a.display()), format!("file://{}", b.display()));
    client.open(&a_uri, a_text);
    client.open(&b_uri, &b_text);

    // Sorting `* Top`'s entries alphabetically: the edit comes.
    let requests = client.edit("org.sort", &b_uri, (2, 0), json!({ "input": "a" }), &mut b_text);
    assert!(methods(&requests).contains(&"workspace/applyEdit"), "{:?}", methods(&requests));
    assert!(b_text.ends_with("* Top\n** a\n** b\n"), "{b_text}");

    // The agenda, an Org file the client opens.
    let requests = client.command("org.agenda.list", &a_uri, 0);
    let shown = requests.iter().find(|request| request.method == "window/showDocument").expect("the agenda");
    let agenda_uri = shown.params["uri"].as_str().unwrap().to_string();
    let mut agenda = std::fs::read_to_string(agenda_uri.trim_start_matches("file://")).unwrap();
    client.open(&agenda_uri, &agenda);
    let actions = client
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": agenda_uri },
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                "context": { "diagnostics": [] }
            }),
        )
        .unwrap();
    let kinds: Vec<&str> = actions.as_array().unwrap().iter().filter_map(|action| action["kind"].as_str()).collect();
    assert!(kinds.contains(&"org.agenda.redo") && !kinds.contains(&"org.agenda.save"), "{kinds:?}");

    // The agenda's new text, as the client applies it and tells.
    let mut version = 1;
    let mut follow = |client: &mut Client, requests: &[Request], agenda: &mut String| {
        for request in requests.iter().filter(|request| request.method == "workspace/applyEdit") {
            let (file, edits) = edits_of(request);
            if file == agenda_uri {
                *agenda = apply(agenda, &edits);
                version += 1;
                client.notify(
                    "textDocument/didChange",
                    json!({ "textDocument": { "uri": agenda_uri, "version": version }, "contentChanges": [{ "text": agenda }] }),
                );
                client.settle();
            }
        }
    };
    let bee = agenda.lines().position(|line| line.contains("Bee")).unwrap() as u32;
    let mut requests = client.edit("org.todo.next", &agenda_uri, (bee, 3), json!({}), &mut b_text);
    client.settle();
    requests.append(&mut client.received);
    follow(&mut client, &requests, &mut agenda);
    assert!(agenda.contains("DONE Bee") && agenda.contains("Write report"), "{agenda}");
    // The category filter of the Bee line hides the other.
    let bee = agenda.lines().position(|line| line.contains("Bee")).unwrap() as u32;
    let mut requests = client.command("org.agenda.filter.category", &agenda_uri, bee);
    client.settle();
    requests.append(&mut client.received);
    follow(&mut client, &requests, &mut agenda);
    assert!(agenda.contains("DONE Bee") && !agenda.contains("Write report"), "{agenda}");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

/// A target that is there but empty, and not open in the editor, is
/// written as a missing one is: an edit into an empty file leaves an empty
/// line after the entry in some of Vim's clients, and yegappan/lsp loses
/// the entry.
/// Zed's extension saves no file it is told to: a capture into a file
/// Zed does not have open is written, not left changed in a buffer it does
/// not show.
#[test]
fn a_capture_for_zed_writes_a_file_it_does_not_have_open() {
    let root = workspace("capture-zed");
    let notes = root.join("inbox.org");
    std::fs::write(&notes, "* Old\n").unwrap();
    let mut options = clock();
    options["command_actions"] = json!(true);
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] =
        json!([{ "key": "n", "description": "Note", "template": "* TODO Captured", "immediate_finish": true }]);
    let mut client = Client::editor(options, None);
    let at = json!({ "textDocument": { "uri": format!("file://{}", root.join("a.org").display()) }, "position": { "line": 0, "character": 0 }, "input": "n" });
    client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [at] })).unwrap();
    client.settle();
    assert!(client.received.iter().all(|request| request.method != "workspace/applyEdit"), "{:?}", client.received);
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "* Old\n* TODO Captured\n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_capture_into_an_empty_file_writes_it() {
    let root = workspace("capture-empty");
    let notes = root.join("inbox.org");
    std::fs::write(&notes, "").unwrap();
    let mut options = clock();
    options["org_default_notes_file"] = json!(notes.display().to_string());
    options["org_capture_templates"] =
        json!([{ "key": "n", "description": "Note", "template": "* TODO Captured", "immediate_finish": true }]);
    let mut client = Client::editor(options, None);
    let at = json!({ "textDocument": { "uri": format!("file://{}", root.join("a.org").display()) }, "position": { "line": 0, "character": 0 }, "input": "n" });
    let done = client.request("workspace/executeCommand", json!({ "command": "org.capture", "arguments": [at] }));
    assert_eq!(done, Ok(Value::Null));
    client.settle();
    assert!(client.received.iter().all(|request| request.method != "workspace/applyEdit"), "{:?}", client.received);
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "* TODO Captured\n");
    client.shutdown();
    std::fs::remove_dir_all(root).unwrap();
}
