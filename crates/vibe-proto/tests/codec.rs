//! Codec, framing, and handshake tests for `vibe-proto`.

use bytes::{BufMut, Bytes, BytesMut};
use tokio_util::codec::{Decoder, Encoder};
use vibe_proto::*;

fn encode(frame: Frame) -> BytesMut {
    let mut buf = BytesMut::new();
    FrameCodec.encode(frame, &mut buf).expect("encode");
    buf
}

fn decode_one(buf: &mut BytesMut) -> Frame {
    let frame = FrameCodec
        .decode(buf)
        .expect("decode")
        .expect("complete frame");
    assert!(buf.is_empty(), "codec left {} trailing bytes", buf.len());
    frame
}

fn agent(id: &str) -> AgentRef {
    AgentRef {
        id: id.into(),
        kind: "claude".into(),
    }
}

fn project() -> ProjectInfo {
    ProjectInfo {
        id: "my-app".into(),
        name: "My App".into(),
        path: "/home/u/vibed/my-app".into(),
        branch: Some("main".into()),
        active_sessions: 2,
        last_opened: Some(1_766_300_000),
        external: false,
    }
}

fn session() -> SessionInfo {
    SessionInfo {
        id: "0b6c3a0e-8f1d-4a52-9d5e-2f7c1a3b4c5d".into(),
        project_id: "my-app".into(),
        title: Some("Fix login".into()),
        branch: "vibe/fix-login".into(),
        worktree_path: "/home/u/vibed/.worktrees/fix-login".into(),
        agent: "claude".into(),
        status: SessionStatus::Exited { code: Some(-1) },
        view: ViewMode::Chat,
        files: vec![
            ChangedFile {
                path: "src/a.rs".into(),
                status: FileStatus::Renamed {
                    from: "src/old.rs".into(),
                },
                additions: 10,
                deletions: 3,
                agents: vec![agent("main"), agent("sub-1")],
                uncertain: true,
            },
            ChangedFile {
                path: "b.txt".into(),
                status: FileStatus::Untracked,
                additions: 0,
                deletions: 0,
                agents: vec![],
                uncertain: false,
            },
        ],
        created_at: 1_766_300_123,
    }
}

fn client_samples() -> Vec<ClientMsg> {
    let sid = || "sess-1".to_string();
    vec![
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("t0k".into()),
        },
        ClientMsg::Hello {
            version: 7,
            token: None,
        },
        ClientMsg::ListProjects,
        ClientMsg::CreateProject { name: "new".into() },
        ClientMsg::AddExistingProject {
            path: "/src/thing".into(),
        },
        ClientMsg::OpenProject {
            project_id: "my-app".into(),
        },
        ClientMsg::CreateSession {
            project_id: "my-app".into(),
            base: Some("main".into()),
            agent: Some("claude".into()),
            prompt: Some("do the thing".into()),
        },
        ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: None,
            prompt: None,
        },
        ClientMsg::ListSessions {
            project_id: Some("my-app".into()),
        },
        ClientMsg::ListSessions { project_id: None },
        ClientMsg::Attach {
            session_id: sid(),
            since_offset: Some(u64::MAX),
        },
        ClientMsg::Attach {
            session_id: sid(),
            since_offset: None,
        },
        ClientMsg::Detach { session_id: sid() },
        ClientMsg::PtyInput {
            session_id: sid(),
            bytes: vec![0x1b, b'[', b'A', 0xff, 0x00],
        },
        ClientMsg::PtyResize {
            session_id: sid(),
            cols: 120,
            rows: 40,
        },
        ClientMsg::ChatSend {
            session_id: sid(),
            blocks: vec![
                ContentBlock::Text("héllo 🦀".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: vec![0x89, b'P', b'N', b'G'],
                },
                ContentBlock::File {
                    name: "a.rs".into(),
                    path: "src/a.rs".into(),
                },
            ],
        },
        ClientMsg::Interrupt { session_id: sid() },
        ClientMsg::SwitchView {
            session_id: sid(),
            view: ViewMode::Console,
        },
        ClientMsg::PermissionReply {
            session_id: sid(),
            request_id: "r1".into(),
            allow: true,
        },
        ClientMsg::GetDiff {
            session_id: sid(),
            path: Some("src/a.rs".into()),
            mode: DiffMode::SideBySide,
        },
        ClientMsg::GetDiff {
            session_id: sid(),
            path: None,
            mode: DiffMode::Unified,
        },
        ClientMsg::ReadFile {
            scope: FileScope::Project {
                project_id: "p".into(),
            },
            path: "README.md".into(),
        },
        ClientMsg::UploadFile {
            scope: FileScope::Session { session_id: sid() },
            path: "img.png".into(),
            bytes: (0..=255).collect(),
        },
        ClientMsg::ListDir {
            scope: FileScope::Session { session_id: sid() },
            path: ".".into(),
        },
        ClientMsg::Merge {
            session_id: sid(),
            strategy: MergeStrategy::Local,
        },
        ClientMsg::Merge {
            session_id: sid(),
            strategy: MergeStrategy::PullRequest {
                title: "T".into(),
                body: "B".into(),
            },
        },
        ClientMsg::EndSession {
            session_id: sid(),
            cleanup: true,
        },
        ClientMsg::Ping,
    ]
}

fn server_samples() -> Vec<ServerMsg> {
    let sid = || "sess-1".to_string();
    let a = agent("main");
    let events = vec![
        AgentEvent::MessageDelta { text: "hi".into() },
        AgentEvent::ToolStart {
            tool_use_id: "tu1".into(),
            tool_name: "Edit".into(),
            agent: a.clone(),
            paths: vec!["src/a.rs".into()],
        },
        AgentEvent::ToolEnd {
            tool_use_id: "tu1".into(),
            agent: a.clone(),
            paths: vec![],
            ok: false,
        },
        AgentEvent::SubagentStart {
            agent: agent("sub-1"),
        },
        AgentEvent::SubagentStop {
            agent: agent("sub-1"),
        },
        AgentEvent::TitleChanged {
            title: "New title".into(),
        },
        AgentEvent::TurnDone,
        AgentEvent::PermissionAsk {
            request_id: "r1".into(),
            tool_name: "Bash".into(),
            summary: "rm -rf".into(),
        },
        AgentEvent::Notification {
            kind: "idle".into(),
            message: "waiting".into(),
        },
    ];
    let mut v = vec![
        ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
            daemon_version: "0.1.0".into(),
            host: "box".into(),
            projects_root: "/home/u/vibed".into(),
        },
        ServerMsg::Projects(vec![
            project(),
            ProjectInfo {
                external: true,
                branch: None,
                last_opened: None,
                ..project()
            },
        ]),
        ServerMsg::Projects(vec![]),
        ServerMsg::ProjectOpened(project()),
        ServerMsg::Sessions(vec![session()]),
        ServerMsg::SessionCreated(session()),
        ServerMsg::Attached {
            session_id: sid(),
            channel: 42,
            replay_from: 1 << 40,
            snapshot: Some(vec![0, 1, 0xfe]),
        },
        ServerMsg::Attached {
            session_id: sid(),
            channel: 1,
            replay_from: 0,
            snapshot: None,
        },
        ServerMsg::SessionUpdated(SessionInfo {
            status: SessionStatus::NeedsInput,
            title: None,
            ..session()
        }),
        ServerMsg::DiffResult(DiffResult {
            session_id: sid(),
            files: vec![FileDiff {
                path: "src/a.rs".into(),
                old_path: Some("src/old.rs".into()),
                status: FileStatus::Modified,
                rows: vec![
                    DiffRow {
                        kind: RowKind::HunkHeader,
                        old_line: None,
                        new_line: None,
                        text: "@@ -1 +1 @@".into(),
                        highlights: vec![],
                    },
                    DiffRow {
                        kind: RowKind::Context,
                        old_line: Some(1),
                        new_line: Some(1),
                        text: "fn a() {}".into(),
                        highlights: vec![],
                    },
                    DiffRow {
                        kind: RowKind::Removed,
                        old_line: Some(2),
                        new_line: None,
                        text: "let x = 1;".into(),
                        highlights: vec![Span {
                            start: 0,
                            end: 3,
                            style: 7,
                            emphasis: false,
                        }],
                    },
                    DiffRow {
                        kind: RowKind::Added,
                        old_line: None,
                        new_line: Some(2),
                        text: "let x = 2;".into(),
                        highlights: vec![Span {
                            start: 8,
                            end: 9,
                            style: 0,
                            emphasis: true,
                        }],
                    },
                    DiffRow {
                        kind: RowKind::Collapsed { count: 30 },
                        old_line: None,
                        new_line: None,
                        text: String::new(),
                        highlights: vec![],
                    },
                ],
                binary: false,
            }],
        }),
        ServerMsg::DirListing {
            path: ".".into(),
            entries: vec![
                DirEntry {
                    name: "src".into(),
                    is_dir: true,
                    size: 0,
                },
                DirEntry {
                    name: "Cargo.toml".into(),
                    is_dir: false,
                    size: 512,
                },
            ],
        },
        ServerMsg::FileContent {
            path: "logo.png".into(),
            bytes: vec![0x89, 0x50, 0xff],
            is_binary: true,
        },
        ServerMsg::MergeResult(MergeResult {
            session_id: sid(),
            ok: false,
            pr_url: Some("https://example.com/pr/1".into()),
            conflicts: vec!["src/a.rs".into()],
            message: "conflicts".into(),
        }),
        ServerMsg::Ok,
        ServerMsg::Pong,
        ServerMsg::Error {
            code: ErrorCode::VersionMismatch,
            message: "upgrade".into(),
        },
        ServerMsg::Error {
            code: ErrorCode::NotFound,
            message: "nope".into(),
        },
    ];
    v.extend(events.into_iter().map(|event| ServerMsg::AgentEvent {
        session_id: sid(),
        event,
    }));
    v
}

#[test]
fn every_control_message_round_trips() {
    let msgs: Vec<Message> = client_samples()
        .into_iter()
        .map(Message::from)
        .chain(server_samples().into_iter().map(Message::from))
        .collect();
    assert!(msgs.len() > 40);

    for (i, msg) in msgs.into_iter().enumerate() {
        let frame = Frame::Control(Envelope {
            channel: i as u32 * 7,
            req_id: if i % 2 == 0 { Some(i as u64) } else { None },
            msg,
        });
        let mut buf = encode(frame.clone());
        assert_eq!(decode_one(&mut buf), frame, "sample #{i}");
    }
}

#[test]
fn control_frame_header_layout() {
    let mut buf = encode(Frame::Control(Envelope {
        channel: 0x0102_0304,
        req_id: None,
        msg: ClientMsg::Ping.into(),
    }));
    let len = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as usize;
    assert_eq!(len, buf.len() - 4);
    assert_eq!(buf[4], 0, "control kind");
    assert_eq!(&buf[5..9], &[1, 2, 3, 4]);
    decode_one(&mut buf);
}

#[test]
fn pty_data_round_trips_raw_bytes() {
    let raw: Vec<u8> = vec![
        0xff, 0xfe, 0x00, 0x1b, b'[', b'3', b'1', b'm', 0xc3, 0x28, 0x80,
    ];
    let frame = Frame::PtyData {
        channel: 9,
        offset: 0xdead_beef_1234,
        bytes: Bytes::from(raw.clone()),
    };
    let mut buf = encode(frame.clone());

    // Wire layout: header, then u64 BE offset, then the bytes verbatim.
    assert_eq!(buf[4], 1, "pty kind");
    assert_eq!(&buf[5..9], &9u32.to_be_bytes());
    assert_eq!(&buf[9..17], &0xdead_beef_1234u64.to_be_bytes());
    assert_eq!(&buf[17..], &raw[..]);

    match decode_one(&mut buf) {
        Frame::PtyData {
            channel,
            offset,
            bytes,
        } => {
            assert_eq!(channel, 9);
            assert_eq!(offset, 0xdead_beef_1234);
            assert_eq!(&bytes[..], &raw[..]);
        }
        other => panic!("expected PtyData, got {other:?}"),
    }
}

#[test]
fn empty_pty_data_round_trips() {
    let frame = Frame::PtyData {
        channel: 3,
        offset: 5,
        bytes: Bytes::new(),
    };
    let mut buf = encode(frame.clone());
    assert_eq!(decode_one(&mut buf), frame);
}

#[test]
fn partial_reads_yield_frame_only_when_complete() {
    let frame = Frame::Control(Envelope {
        channel: 1,
        req_id: Some(99),
        // DiffResult: a meaty, nested payload.
        msg: server_samples()
            .into_iter()
            .find(|m| matches!(m, ServerMsg::DiffResult(_)))
            .unwrap()
            .into(),
    });
    let encoded = encode(frame.clone());

    let mut codec = FrameCodec;
    let mut buf = BytesMut::new();
    for (i, b) in encoded.iter().enumerate() {
        buf.put_u8(*b);
        let out = codec.decode(&mut buf).expect("decode");
        if i + 1 < encoded.len() {
            assert!(out.is_none(), "frame yielded early at byte {i}");
        } else {
            assert_eq!(out, Some(frame.clone()));
        }
    }
    assert!(buf.is_empty());
}

#[test]
fn concatenated_frames_decode_separately() {
    let a = Frame::Control(Envelope {
        channel: 0,
        req_id: Some(1),
        msg: ClientMsg::ListProjects.into(),
    });
    let b = Frame::PtyData {
        channel: 5,
        offset: 100,
        bytes: Bytes::from_static(b"\xffhello"),
    };
    let mut buf = encode(a.clone());
    buf.extend_from_slice(&encode(b.clone()));

    let mut codec = FrameCodec;
    assert_eq!(codec.decode(&mut buf).unwrap(), Some(a));
    assert_eq!(codec.decode(&mut buf).unwrap(), Some(b));
    assert_eq!(codec.decode(&mut buf).unwrap(), None);
    assert!(buf.is_empty());
}

#[test]
fn oversize_frame_header_is_rejected() {
    let mut buf = BytesMut::new();
    buf.put_u32(MAX_FRAME_LEN as u32 + 1);
    buf.put_u8(1);
    let err = FrameCodec.decode(&mut buf).unwrap_err();
    assert!(
        matches!(err, ProtoError::FrameTooLarge { len } if len == MAX_FRAME_LEN + 1),
        "{err:?}"
    );
}

#[test]
fn oversize_frame_is_rejected_on_encode() {
    let frame = Frame::PtyData {
        channel: 1,
        offset: 0,
        bytes: Bytes::from(vec![0u8; MAX_FRAME_LEN]),
    };
    let mut buf = BytesMut::new();
    let err = FrameCodec.encode(frame, &mut buf).unwrap_err();
    assert!(matches!(err, ProtoError::FrameTooLarge { .. }), "{err:?}");
    assert!(buf.is_empty(), "nothing written on error");
}

#[test]
fn unknown_kind_is_rejected() {
    let mut buf = BytesMut::new();
    buf.put_u32(5);
    buf.put_u8(0x7f);
    buf.put_u32(0);
    let err = FrameCodec.decode(&mut buf).unwrap_err();
    assert!(matches!(err, ProtoError::UnknownKind(0x7f)), "{err:?}");
}

#[test]
fn truncated_frames_are_malformed() {
    // len too small to hold kind + channel.
    let mut buf = BytesMut::new();
    buf.put_u32(2);
    buf.put_u8(0);
    buf.put_u8(0);
    assert!(matches!(
        FrameCodec.decode(&mut buf).unwrap_err(),
        ProtoError::Malformed(_)
    ));

    // PtyData too short to hold its offset.
    let mut buf = BytesMut::new();
    buf.put_u32(5 + 3);
    buf.put_u8(1);
    buf.put_u32(1);
    buf.put_slice(&[1, 2, 3]);
    assert!(matches!(
        FrameCodec.decode(&mut buf).unwrap_err(),
        ProtoError::Malformed(_)
    ));
}

#[test]
fn garbage_control_payload_is_decode_error() {
    let mut buf = BytesMut::new();
    buf.put_u32(5 + 2);
    buf.put_u8(0);
    buf.put_u32(0);
    buf.put_slice(&[0xff, 0xff]);
    assert!(matches!(
        FrameCodec.decode(&mut buf).unwrap_err(),
        ProtoError::Decode(_)
    ));
}

#[test]
fn version_check() {
    assert!(check_version(PROTOCOL_VERSION).is_ok());
    let err = check_version(PROTOCOL_VERSION + 1).unwrap_err();
    assert!(
        matches!(err, ProtoError::VersionMismatch { client, server } if client == PROTOCOL_VERSION + 1 && server == PROTOCOL_VERSION),
        "{err:?}"
    );
}
