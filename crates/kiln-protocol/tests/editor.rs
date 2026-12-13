use kiln_protocol::editor::{EditorId, RemoteOpenTarget, build_remote_open_url};

#[test]
fn remote_folder_urls_match_t3() {
    for (editor, host, user, path, expected) in [
        (
            EditorId::VsCode,
            "sol",
            None,
            "/work/project",
            "vscode://vscode-remote/ssh-remote+sol/work/project?windowId=_blank",
        ),
        (
            EditorId::VsCode,
            "ssh.example.com",
            Some("vm+demo"),
            "/workspace/project",
            "vscode://vscode-remote/ssh-remote+7b22686f73744e616d65223a227373682e6578616d706c652e636f6d222c2275736572223a22766d2b64656d6f227d/workspace/project?windowId=_blank",
        ),
        (
            EditorId::VsCodeInsiders,
            "sol",
            Some("admin-user"),
            "/tmp/my file #1",
            "vscode-insiders://vscode-remote/ssh-remote+admin-user%40sol/tmp/my%20file%20%231?windowId=_blank",
        ),
        (
            EditorId::Zed,
            "sol",
            Some("vm+demo"),
            "/tmp/my file #1",
            "zed://ssh/vm%2Bdemo@sol/tmp/my%20file%20%231",
        ),
    ] {
        let target: RemoteOpenTarget = serde_json::from_value(match user {
            Some(user) => serde_json::json!({"kind":"tailscale","host":host,"username":user}),
            None => serde_json::json!({"kind":"tailscale","host":host}),
        })
        .unwrap();
        assert_eq!(
            build_remote_open_url(editor, &target, path).as_deref(),
            Some(expected)
        );
    }
}
