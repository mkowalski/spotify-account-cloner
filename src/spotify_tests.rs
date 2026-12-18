use super::*;
use crate::migrate::Destination;
use std::thread;
use tiny_http::{Header, Response, Server};

#[test]
fn rejects_untrusted_pagination() {
    let base = Url::parse("https://api.spotify.com/v1/").unwrap();
    for bad in [
        "https://not-spotify.example/v1/me/tracks",
        "https://api.spotify.com.evil.example/v1/me/tracks",
        "http://api.spotify.com/v1/me/tracks",
        "https://api.spotify.com:8888/v1/me/tracks",
        "https://someone@api.spotify.com/v1/me/tracks",
        "https://api.spotify.com/v1/me/albums",
        "https://api.spotify.com/v1/me/tracks#fragment",
    ] {
        assert!(
            validate_next(&base, "/v1/me/tracks", Url::parse(bad).unwrap()).is_err(),
            "{bad}"
        );
    }
    assert!(
        validate_next(
            &base,
            "/v1/me/tracks",
            Url::parse("https://api.spotify.com/v1/me/tracks?offset=20").unwrap()
        )
        .is_ok()
    );
}

#[test]
fn decoding_distinguishes_relinked_local_and_deleted_items() {
    for (item, expected) in [
        (
            json!({"item":{"uri":"spotify:track:market","linked_from":{"uri":"spotify:track:original"}}}),
            Some("spotify:track:original"),
        ),
        (
            json!({"track":{"uri":"spotify:episode:Ep1"}}),
            Some("spotify:episode:Ep1"),
        ),
        (json!({"item":null}), None),
        (
            json!({"is_local":true,"item":{"uri":"spotify:track:unusable"}}),
            None,
        ),
        (json!({"item":{"uri":"spotify:local:file"}}), None),
        (json!({"item":{"uri":"spotify:chapter:Book1"}}), None),
    ] {
        assert_eq!(playlist_item(&item).as_deref(), expected);
    }
}

#[test]
fn decodes_direct_audiobooks_and_nested_saved_shows() {
    let mut warnings = Vec::new();
    let book = saved_entry(
        &json!({"uri":"spotify:audiobook:book1"}),
        "audiobook",
        &mut warnings,
    )
    .unwrap()
    .unwrap();
    let show = saved_entry(
        &json!({"added_at":"2023-04-20T01:00:00Z", "show":{"uri":"spotify:show:pod1"}}),
        "show",
        &mut warnings,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        library_order(vec![show, book]),
        ["spotify:audiobook:book1", "spotify:show:pod1"]
    );
    assert!(warnings.is_empty());
}

fn mock(f: impl FnOnce(&Server, &str) + Send + 'static) -> (Spotify, thread::JoinHandle<()>) {
    let server = Server::http("127.0.0.1:0").unwrap();
    let location = format!("http://{}", server.server_addr());
    let base = Url::parse(&format!("{location}/v1/")).unwrap();
    let handle = thread::spawn(move || f(&server, &location));
    (
        Spotify::new(
            crate::oauth::http_client().unwrap(),
            crate::oauth::test_session(),
            base,
        ),
        handle,
    )
}

fn expect(server: &Server, method: &str, target: &str) -> tiny_http::Request {
    let request = server
        .recv_timeout(Duration::from_secs(4))
        .unwrap()
        .expect("missing request");
    assert_eq!(request.method().as_str(), method);
    assert_eq!(request.url(), target);
    assert!(
        request
            .headers()
            .iter()
            .any(|header| header.field.equiv("Authorization")
                && header.value.as_str() == "Bearer fixture-token")
    );
    request
}

fn reply(request: tiny_http::Request, data: Value) {
    request
        .respond(
            Response::from_string(data.to_string())
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap()),
        )
        .unwrap();
}

#[test]
fn follows_cursor_pages_and_keeps_episode_types_on_subsequent_pages() {
    let (mut api, thread) = mock(|server, base| {
        let req = expect(
            server,
            "GET",
            "/v1/playlists/list1/items?limit=50&additional_types=episode",
        );
        reply(
            req,
            json!({
                "items":[{"item":{"uri":"spotify:track:A"}}],
                "next":format!("{base}/v1/playlists/list1/items?offset=50")
            }),
        );
        let req = expect(
            server,
            "GET",
            "/v1/playlists/list1/items?offset=50&additional_types=episode",
        );
        reply(
            req,
            json!({"items":[{"item":{"uri":"spotify:episode:B"}},{"item":null}], "next":null}),
        );
    });
    assert_eq!(
        api.read_items("list1").unwrap(),
        [
            Some("spotify:track:A".into()),
            Some("spotify:episode:B".into()),
            None
        ]
    );
    thread.join().unwrap();
}

#[test]
fn library_save_includes_length_for_empty_put() {
    let (mut api, thread) = mock(|server, _| {
        let request = expect(server, "PUT", "/v1/me/library?uris=spotify%3Aalbum%3AAlbum");
        let has_empty_length = request
            .headers()
            .iter()
            .any(|header| header.field.equiv("Content-Length") && header.value.as_str() == "0");
        request
            .respond(Response::empty(if has_empty_length { 200 } else { 411 }))
            .unwrap();
    });
    assert!(api.save("spotify:album:Album").unwrap());
    thread.join().unwrap();
}

#[test]
fn library_and_playlist_writes_use_current_endpoints() {
    let (mut api, thread) = mock(|server, _| {
        reply(
            expect(
                server,
                "GET",
                "/v1/me/library/contains?uris=spotify%3Aalbum%3AAlbum",
            ),
            json!([false]),
        );
        expect(server, "PUT", "/v1/me/library?uris=spotify%3Aalbum%3AAlbum")
            .respond(Response::empty(200))
            .unwrap();
        let mut request = expect(server, "POST", "/v1/me/playlists");
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        assert_eq!(body, json!({"name":"staging","public":false}));
        reply(request, json!({"id":"created"}));
        let mut request = expect(server, "POST", "/v1/playlists/created/items");
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        assert_eq!(body, json!({"uris":["spotify:track:A","spotify:track:A"]}));
        reply(request, json!({"snapshot_id":"snapshot"}));
    });
    assert_eq!(
        api.contains(&["spotify:album:Album".into()]).unwrap(),
        [false]
    );
    assert!(api.save("spotify:album:Album").unwrap());
    assert_eq!(api.create_staging("staging").unwrap(), "created");
    api.append(
        "created",
        &["spotify:track:A".into(), "spotify:track:A".into()],
    )
    .unwrap();
    thread.join().unwrap();
}

#[test]
fn rate_limit_retries_only_after_definitive_rejection() {
    let (api, thread) = mock(|server, _| {
        expect(server, "POST", "/v1/me/playlists")
            .respond(
                Response::empty(429).with_header(Header::from_bytes("Retry-After", "0").unwrap()),
            )
            .unwrap();
        reply(
            expect(server, "POST", "/v1/me/playlists"),
            json!({"id":"created"}),
        );
    });
    let directory = tempfile::tempdir().unwrap();
    let (_audit, audit_path) = crate::audit::Audit::start(directory.path()).unwrap();
    let (trace, path) = HttpTrace::start(&audit_path).unwrap();
    let mut api = api.with_http_trace(trace.for_account("destination"));
    assert_eq!(api.create_staging("staging").unwrap(), "created");
    thread.join().unwrap();
    let dump = std::fs::read_to_string(path).unwrap();
    assert!(!dump.contains("fixture-token"));
    let events: Vec<Value> = dump
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 4);
    for (index, pair) in events.as_chunks::<2>().0.iter().enumerate() {
        let request = &pair[0]["details"];
        let response = &pair[1]["details"];
        assert_eq!(pair[0]["event"], "http_request");
        assert_eq!(pair[1]["event"], "http_response");
        assert_eq!(request["id"], index + 1);
        assert_eq!(request["id"], response["id"]);
        assert_eq!(request["account"], "destination");
        assert_eq!(request["method"], "POST");
        assert!(
            request["url"]
                .as_str()
                .unwrap()
                .ends_with("/v1/me/playlists")
        );
        let body: Value = serde_json::from_str(request["body"]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["name"], "staging");
    }
    assert_eq!(events[1]["details"]["status"], 429);
    assert_eq!(events[1]["details"]["body"]["text"], "");
    assert_eq!(events[3]["details"]["status"], 200);
    assert_eq!(events[3]["details"]["body"]["text"], r#"{"id":"created"}"#);
}

#[test]
fn quota_response_is_not_retried_even_with_a_short_delay() {
    let (mut api, thread) = mock(|server, _| {
        expect(server, "POST", "/v1/me/playlists")
            .respond(
                Response::from_string(r#"{"error":{"reason":"QUOTA_EXCEEDED"}}"#)
                    .with_status_code(429)
                    .with_header(Header::from_bytes("Retry-After", "0").unwrap()),
            )
            .unwrap();
        assert!(
            server
                .recv_timeout(Duration::from_millis(150))
                .unwrap()
                .is_none()
        );
    });
    let error = api.create_staging("staging").unwrap_err();
    assert!(format!("{error:#}").contains("quota exceeded"));
    assert!(format!("{error:#}").contains("Retry-After: 0 s"));
    thread.join().unwrap();
}

#[test]
fn short_term_rate_limit_without_header_is_retried() {
    let (mut api, thread) = mock(|server, _| {
        expect(server, "POST", "/v1/me/playlists")
            .respond(Response::empty(429))
            .unwrap();
        reply(
            expect(server, "POST", "/v1/me/playlists"),
            json!({"id":"created"}),
        );
    });
    assert_eq!(api.create_staging("staging").unwrap(), "created");
    thread.join().unwrap();
}

#[test]
fn short_rate_limit_stops_after_two_retries() {
    let (mut api, thread) = mock(|server, _| {
        for _ in 0..3 {
            expect(server, "POST", "/v1/me/playlists")
                .respond(
                    Response::empty(429)
                        .with_header(Header::from_bytes("Retry-After", "0").unwrap()),
                )
                .unwrap();
        }
        assert!(
            server
                .recv_timeout(Duration::from_millis(150))
                .unwrap()
                .is_none()
        );
    });
    let error = api.create_staging("staging").unwrap_err();
    assert!(format!("{error:#}").contains("429"));
    thread.join().unwrap();
}

#[test]
fn rejects_a_pagination_cycle() {
    let (mut api, thread) = mock(|server, base| {
        reply(
            expect(server, "GET", "/v1/me/playlists?limit=50"),
            json!({
                "items":[], "next":format!("{base}/v1/me/playlists?limit=50")
            }),
        );
    });
    assert!(
        api.playlists()
            .unwrap_err()
            .to_string()
            .contains("pagination loop")
    );
    thread.join().unwrap();
}

#[test]
fn inventory_reads_all_transferable_collections_and_keeps_follows_by_reference() {
    let (mut api, thread) = mock(|server, base| {
        reply(
            expect(server, "GET", "/v1/me"),
            json!({
                "id":"legacy", "account_id":"immutable", "display_name":"Source"
            }),
        );
        for (path, kind, id) in [
            ("tracks", "track", "Track"),
            ("albums", "album", "Album"),
            ("episodes", "episode", "Episode"),
            ("shows", "show", "Show"),
        ] {
            let mut item = json!({"added_at": "2022-02-01T00:00:00Z"});
            item[kind] = json!({"uri":format!("spotify:{kind}:{id}")});
            reply(
                expect(server, "GET", &format!("/v1/me/{path}?limit=50")),
                json!({"items":[item]}),
            );
        }
        reply(
            expect(server, "GET", "/v1/me/audiobooks?limit=50"),
            json!({
                "items":[{"uri":"spotify:audiobook:Book"}]
            }),
        );
        reply(
            expect(server, "GET", "/v1/me/following?limit=50&type=artist"),
            json!({
                "artists":{"items":[{"uri":"spotify:artist:Artist"}], "next":format!("{base}/v1/me/following?after=Artist")}
            }),
        );
        reply(
            expect(server, "GET", "/v1/me/following?after=Artist&type=artist"),
            json!({
                "artists":{"items":[{"uri":"spotify:artist:After"}]}
            }),
        );
        reply(
            expect(server, "GET", "/v1/me/playlists?limit=50"),
            json!({
                "items":[
                    {"id":"Owned","name":"Same name","owner":{"id":"legacy"},"public":false,"description":"Memo","collaborative":true},
                    {"id":"Followed","name":"Same name","owner":{"id":"friend"},"public":true}
                ]
            }),
        );
        reply(
            expect(
                server,
                "GET",
                "/v1/playlists/Owned/items?limit=50&additional_types=episode",
            ),
            json!({
                "items":[{"item":{"uri":"spotify:track:Song"}},{"is_local":true},{"item":{"uri":"spotify:track:Song"}}]
            }),
        );
    });
    let account = api.account().unwrap();
    let snapshot = api.snapshot(&account, &["friend".into()]).unwrap();
    assert_eq!(
        snapshot.library,
        [
            "spotify:audiobook:Book",
            "spotify:artist:Artist",
            "spotify:artist:After",
            "spotify:user:friend",
            "spotify:playlist:Followed",
            "spotify:track:Track",
            "spotify:album:Album",
            "spotify:episode:Episode",
            "spotify:show:Show",
        ]
    );
    let [owned] = &snapshot.playlists[..] else {
        panic!("expected exactly one owned playlist");
    };
    assert_eq!(owned.id, "Owned");
    assert_eq!(owned.description.as_deref(), Some("Memo"));
    assert!(!owned.public);
    assert!(owned.collaborative);
    assert_eq!(owned.items, ["spotify:track:Song", "spotify:track:Song"]);
    assert_eq!(snapshot.warnings.len(), 1);
    assert!(snapshot.warnings[0].contains("skipped 1 local"));
    thread.join().unwrap();
}

#[test]
fn source_export_keeps_metadata_order_and_marks_unreadable_playlists() {
    let (mut api, thread) = mock(|server, _| {
        for path in ["tracks", "albums", "episodes", "shows", "audiobooks"] {
            let items = if path == "tracks" {
                json!([{"added_at":"2022-02-01T00:00:00Z","track":{"uri":"spotify:track:Track","name":"Title"}}])
            } else {
                json!([])
            };
            reply(
                expect(server, "GET", &format!("/v1/me/{path}?limit=50")),
                json!({"items":items}),
            );
        }
        reply(
            expect(server, "GET", "/v1/me/following?limit=50&type=artist"),
            json!({"artists":{"items":[{"uri":"spotify:artist:Artist","name":"Band"}]}}),
        );
        reply(
            expect(server, "GET", "/v1/me/playlists?limit=50"),
            json!({"items":[
                {"id":"Followed","name":"Followed list","owner":{"id":"friend"}},
                {"id":"Unavailable","name":"Spotify Mix","owner":{"id":"spotify"}}
            ]}),
        );
        let rows = json!([{"item":{"uri":"spotify:track:Track"}},{"item":null},{"item":{"uri":"spotify:track:Track"}}]);
        reply(
            expect(
                server,
                "GET",
                "/v1/playlists/Followed/items?limit=50&additional_types=episode",
            ),
            json!({"items":rows}),
        );
        expect(
            server,
            "GET",
            "/v1/playlists/Unavailable/items?limit=50&additional_types=episode",
        )
        .respond(Response::empty(404))
        .unwrap();
    });
    let account = Account {
        account_id: "source".into(),
        id: "legacy".into(),
        display_name: None,
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("snapshot.json");
    let export = api.resumable_source_export(&account, &path).unwrap();
    assert!(export.write_new(&path).is_err());
    let data: Value = serde_json::from_reader(std::fs::File::open(&path).unwrap()).unwrap();
    assert_eq!(data["version"], 1);
    assert_eq!(data["saved_tracks"][0]["added_at"], "2022-02-01T00:00:00Z");
    assert_eq!(data["saved_tracks"][0]["track"]["name"], "Title");
    assert_eq!(data["followed_artists"][0]["name"], "Band");
    assert_eq!(data["playlists"][0]["playlist"]["id"], "Followed");
    assert_eq!(
        data["playlists"][0]["items"],
        json!([
            {"item":{"uri":"spotify:track:Track"}},{"item":null},{"item":{"uri":"spotify:track:Track"}}
        ])
    );
    assert!(data["playlists"][1]["items"].is_null());
    assert_eq!(data["playlists"][1]["items_http_status"], 404);
    let snapshot = SourceExport::read(&path)
        .unwrap()
        .migration_snapshot(&[])
        .unwrap();
    assert_eq!(
        snapshot.library,
        [
            "spotify:artist:Artist",
            "spotify:playlist:Unavailable",
            "spotify:playlist:Followed",
            "spotify:track:Track"
        ]
    );
    thread.join().unwrap();
}

#[test]
fn export_reuses_successful_pages_after_a_quota_stop() {
    let (mut api, thread) = mock(|server, base| {
        reply(
            expect(server, "GET", "/v1/me/tracks?limit=50"),
            json!({
                "items":[{"track":{"uri":"spotify:track:First"}}],
                "next":format!("{base}/v1/me/tracks?offset=50")
            }),
        );
        expect(server, "GET", "/v1/me/tracks?offset=50")
            .respond(
                Response::from_string(r#"{"error":{"reason":"QUOTA_EXCEEDED"}}"#)
                    .with_status_code(429)
                    .with_header(Header::from_bytes("Retry-After", "86400").unwrap()),
            )
            .unwrap();
        reply(
            expect(server, "GET", "/v1/me/tracks?offset=50"),
            json!({
                "items":[{"track":{"uri":"spotify:track:Second"}}]
            }),
        );
        for path in ["albums", "episodes", "shows", "audiobooks"] {
            reply(
                expect(server, "GET", &format!("/v1/me/{path}?limit=50")),
                json!({"items":[]}),
            );
        }
        reply(
            expect(server, "GET", "/v1/me/following?limit=50&type=artist"),
            json!({"artists":{"items":[]}}),
        );
        reply(
            expect(server, "GET", "/v1/me/playlists?limit=50"),
            json!({"items":[]}),
        );
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("snapshot.json");
    let account = Account {
        account_id: "source".into(),
        id: "legacy".into(),
        display_name: None,
    };
    let result = api.resumable_source_export(&account, &path);
    assert!(format!("{:#}", result.err().unwrap()).contains("Retry-After: 86400 s"));
    assert!(!path.exists());
    let mut resumed = Spotify::new(
        crate::oauth::http_client().unwrap(),
        crate::oauth::test_session(),
        api.base.clone(),
    );
    let export = resumed.resumable_source_export(&account, &path).unwrap();
    assert_eq!(
        export.library["saved_tracks"],
        [
            json!({"track":{"uri":"spotify:track:First"}}),
            json!({"track":{"uri":"spotify:track:Second"}})
        ]
    );
    let another = Account {
        account_id: "different".into(),
        ..account.clone()
    };
    assert!(
        SourceExport::read(&path)
            .unwrap()
            .check_source(&another)
            .is_err()
    );
    thread.join().unwrap();
}

#[test]
fn export_checkpoints_are_locked_and_bound_to_one_source() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("snapshot.json");
    let account = Account {
        account_id: "source".into(),
        id: "legacy".into(),
        display_name: None,
    };
    let another = Account {
        account_id: "different".into(),
        ..account.clone()
    };
    let checkpoint = ExportCheckpoint::open(&path, &account).unwrap();
    assert!(ExportCheckpoint::open(&path, &account).is_err());
    drop(checkpoint);
    assert!(ExportCheckpoint::open(&path, &another).is_err());
    assert!(ExportCheckpoint::open(&path, &account).is_ok());
}

#[test]
fn does_not_retry_ambiguous_playlist_creation() {
    let (mut api, thread) = mock(|server, _| {
        expect(server, "POST", "/v1/me/playlists")
            .respond(Response::empty(503))
            .unwrap();
        assert!(
            server
                .recv_timeout(Duration::from_millis(100))
                .unwrap()
                .is_none()
        );
    });
    let error = api.create_staging("staging").unwrap_err();
    assert!(error.downcast_ref::<CreateRejected>().is_none());
    thread.join().unwrap();
}

#[test]
fn rate_limit_with_long_wait_is_marked_safe_to_resume() {
    let (mut api, thread) = mock(|server, _| {
        expect(server, "POST", "/v1/me/playlists")
            .respond(
                Response::empty(429)
                    .with_header(Header::from_bytes("Retry-After", "7200").unwrap()),
            )
            .unwrap();
    });
    assert!(
        api.create_staging("staging")
            .unwrap_err()
            .downcast_ref::<CreateRejected>()
            .is_some()
    );
    thread.join().unwrap();
}

#[test]
fn uploads_supplied_cover_before_finalizing_metadata() {
    let (mut api, thread) = mock(|server, _| {
        let mut cover = expect(server, "PUT", "/v1/playlists/copy/images");
        assert!(
            cover
                .headers()
                .iter()
                .any(|header| header.field.equiv("Content-Type")
                    && header.value.as_str() == "image/jpeg")
        );
        let mut body = String::new();
        cover.as_reader().read_to_string(&mut body).unwrap();
        assert_eq!(body, "/9j//9k=");
        cover.respond(Response::empty(202)).unwrap();
        let mut request = expect(server, "PUT", "/v1/playlists/copy");
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        assert_eq!(
            body,
            json!({"name":"Final","public":false,"collaborative":true,"description":"Saved"})
        );
        request.respond(Response::empty(200)).unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("original.jpg"),
        [0xff, 0xd8, 0xff, 0xff, 0xd9],
    )
    .unwrap();
    let playlist = Playlist {
        id: "original".into(),
        name: "Final".into(),
        public: false,
        collaborative: true,
        description: Some("Saved".into()),
        items: vec![],
    };
    api.load_covers(dir.path(), std::slice::from_ref(&playlist))
        .unwrap();
    api.finish("copy", &playlist).unwrap();
    thread.join().unwrap();
}

#[test]
fn oversized_cover_reports_size_not_jpeg_format() {
    let (mut api, thread) = mock(|_, _| {});
    let dir = tempfile::tempdir().unwrap();
    let mut jpeg = vec![0xff, 0xd8, 0xff];
    jpeg.resize(200 * 1024 - 2, 0);
    jpeg.extend([0xff, 0xd9]);
    std::fs::write(dir.path().join("original.jpg"), jpeg).unwrap();
    let playlist = Playlist {
        id: "original".into(),
        name: "Final".into(),
        public: false,
        collaborative: false,
        description: None,
        items: vec![],
    };
    let error = api.load_covers(dir.path(), &[playlist]).unwrap_err();
    assert!(format!("{error:#}").contains("exceeds Spotify"));
    thread.join().unwrap();
}
