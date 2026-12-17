#[path = "support/destination.rs"]
mod destination;
#[path = "support/lite.rs"]
mod lite;
#[path = "support/placement.rs"]
mod placement;
mod support;

use destination::DestinationServer;
use pulsebeam_core::identity::{ParticipantId, RoomId};
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use support::{
    StaticServer, TestResult, capabilities, evaluate_json, managed_driver, mint_development_token,
    navigate,
};
use thirtyfour::{prelude::ChromiumLikeCapabilities, testing::run_browser_test};

const LOAD: &str = include_str!("contracts/load-web.js");

fn root() -> TestResult<PathBuf> {
    std::env::var_os("PULSEBEAM_WEB_FIXTURE_ROOT")
        .map(PathBuf::from)
        .ok_or_else(|| "missing declared SDK browser assets (PULSEBEAM_WEB_FIXTURE_ROOT)".into())
}

fn authorization_expiry() -> TestResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .checked_add(86_400)
        .ok_or_else(|| "test authorization expiry overflow".into())
}

async fn recovery_slice(
    bidi: &thirtyfour::bidi::BiDi,
    context: &thirtyfour::bidi::BrowsingContextId,
    fixture: &StaticServer,
    destination: &DestinationServer,
    expires_at: u64,
) -> TestResult<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::{Duration, timeout};

    let room = RoomId::new("collection-recovery")?;
    let publisher = mint_development_token(
        &room,
        &ParticipantId::new("collection-publisher")?,
        expires_at,
    )?;
    let token = |participant: &str, subscribe: bool| -> TestResult<_> {
        let allow = if subscribe {
            vec!["join", "subscribe"]
        } else {
            vec!["join"]
        };
        Ok(pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(
                serde_json::json!([{ "rooms": [room.as_str()], "allow": allow }]),
            )?,
            participant,
            expires_at,
        )?)
    };
    let viewer = token("collection-viewer", true)?;
    let viewer_withdraw = token("collection-viewer", false)?;
    let recorder = token("collection-recorder", true)?;
    let recorder_withdraw = token("collection-recorder", false)?;
    let mut child = tokio::process::Command::new(
        std::env::var_os("PULSEBEAM_FOREIGN_SMOKE").ok_or("missing Python recorder fixture")?,
    )
    .arg("--record-recovery")
    .arg(destination.endpoint())
    .arg(&recorder.token)
    .arg(room.as_str())
    .env_remove("LD_LIBRARY_PATH")
    .env_remove("LD_PRELOAD")
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .kill_on_drop(true)
    .spawn()?;
    let mut commands = child.stdin.take().ok_or("missing recorder commands")?;
    let mut reports =
        BufReader::new(child.stdout.take().ok_or("missing recorder reports")?).lines();
    let config = serde_json::json!({
        "endpoint": destination.endpoint(), "room": room.as_str(),
        "publisher": publisher, "viewer": viewer.token,
    });
    navigate(bidi, context, fixture.url("index.html")).await?;
    let start = format!(
        "import('./main.js').then(m => {{ globalThis.recovery = m.recoveryFixture({config}); return recovery.first(); }})"
    );
    let (view, recording) = tokio::join!(
        evaluate_json::<String>(bidi, context, &start),
        timeout(Duration::from_secs(12), reports.next_line()),
    );
    let report = recording??;
    let publication = view.map_err(|error| format!("{error}; recorder checkpoint: {report:?}"))?;
    assert_eq!(report, Some(format!("segment 1 {publication}")));
    let mut expect = async |message: &str| -> TestResult<()> {
        let line = timeout(Duration::from_secs(12), reports.next_line()).await??;
        assert_eq!(line.as_deref(), Some(message), "native recorder checkpoint");
        Ok(())
    };
    assert!(evaluate_json::<bool>(bidi, context, "recovery.swap()").await?);
    expect("input swapped").await?;
    commands
        .write_all(format!("withdraw {}\n", recorder_withdraw.token).as_bytes())
        .await?;
    let withdraw = serde_json::to_string(&viewer_withdraw.token)?;
    assert!(evaluate_json::<bool>(bidi, context, &format!("recovery.withdraw({withdraw})")).await?);
    expect("segment ended").await?;
    commands
        .write_all(format!("readmit {}\n", recorder.token).as_bytes())
        .await?;
    let (view, recording) = tokio::join!(
        evaluate_json::<bool>(bidi, context, "recovery.readmit()"),
        timeout(Duration::from_secs(12), reports.next_line()),
    );
    assert!(view.map_err(|error| format!("{error}; recorder readmission: {recording:?}"))?);
    assert_eq!(recording??, Some(format!("segment 2 {publication}")));
    commands.write_all(b"stop\n").await?;
    assert!(
        timeout(Duration::from_secs(5), child.wait())
            .await??
            .success()
    );
    assert!(evaluate_json::<bool>(bidi, context, "recovery.close()").await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn native_platform_smoke() -> TestResult<()> {
    let (destination, lite_endpoint) = DestinationServer::with_lite().await?;
    let server = StaticServer::start(root()?).await?;
    let room = RoomId::new("public-web-contract")?;
    let expires_at = authorization_expiry()?;
    let sender = mint_development_token(&room, &ParticipantId::new("web-sender")?, expires_at)?;
    let receiver = mint_development_token(&room, &ParticipantId::new("web-receiver")?, expires_at)?;
    let renewed_sender = mint_development_token(
        &room,
        &ParticipantId::new("web-sender")?,
        expires_at
            .checked_add(60)
            .ok_or("renewal expiry overflow")?,
    )?;
    let catalog = pulsebeam_server::sign_participant_token(
        &pulsebeam_server::insecure_dev_api_key().unwrap(),
        &serde_json::from_value(serde_json::json!([{
            "rooms": [room.as_str()], "allow": ["join", "discover"]
        }]))?,
        "web-catalog-observer",
        expires_at,
    )?;
    let cold_config = serde_json::json!({
        "endpoint": destination.endpoint(), "room": room.as_str(),
        "senderToken": &sender, "receiverToken": &receiver,
    });
    let cold = format!("import('./contracts/cold-media.js').then(m => m.coldMedia({cold_config}))");
    let cold_only = std::env::var_os("PULSEBEAM_COLD_MEDIA_ONLY").is_some();
    let catalog_only = std::env::var_os("PULSEBEAM_CATALOG_ONLY").is_some();
    let bytes_only = std::env::var_os("PULSEBEAM_SCTP_BYTES_ONLY").is_some();
    let catalog_config = serde_json::json!({
        "endpoint": destination.endpoint(), "room": room.as_str(),
        "senderToken": &sender, "catalogToken": &catalog.token,
    });
    let focused_catalog =
        format!("import('./contracts/catalog.js').then(m => m.focusedCatalog({catalog_config}))");
    let live = include_str!("contracts/live-agent-contract.js")
        .replace("__BYTES_ONLY__", if bytes_only { "true" } else { "false" })
        .replace("__DESTINATION_ENDPOINT__", &destination.endpoint())
        .replace("__SENDER_TOKEN__", &sender)
        .replace("__RECEIVER_TOKEN__", &receiver)
        .replace("__CATALOG_TOKEN__", &catalog.token)
        .replace("__RENEWED_SENDER_TOKEN__", &renewed_sender);
    let mut browser = capabilities()?;
    browser.add_arg("--autoplay-policy=no-user-gesture-required")?;
    let fixture = &server;
    run_browser_test(managed_driver(browser), |driver| async move {
        let bidi = driver.bidi().await?;
        let context = bidi.browsing_context().top_level().await?;
        navigate(&bidi, &context, fixture.url("tests/uniffi-fixture.html")).await?;
        let _: () = evaluate_json(&bidi, &context, LOAD).await?;
        if catalog_only {
            assert!(evaluate_json::<bool>(&bidi, &context, &focused_catalog).await?);
            return Ok(());
        }
        if bytes_only {
            assert!(evaluate_json::<bool>(&bidi, &context, &live).await?);
            return Ok(());
        }
        assert!(evaluate_json::<bool>(&bidi, &context, &cold).await?);
        if cold_only {
            return Ok(());
        }
        navigate(&bidi, &context, fixture.url("tests/uniffi-fixture.html")).await?;
        let _: () = evaluate_json(&bidi, &context, LOAD).await?;
        let video: serde_json::Value = evaluate_json(&bidi, &context, &live)
            .await
            .map_err(|error| format!("connected-media: {error}"))?;
        assert_eq!(video["videoCodec"], "video/H264");
        assert!(
            video["framesEncoded"]
                .as_u64()
                .is_some_and(|frames| frames > 1)
        );
        assert!(
            video["framesDecoded"]
                .as_u64()
                .is_some_and(|frames| frames > 1)
        );
        eprintln!("Chromium live video: {video}");
        let rejections: usize = evaluate_json(
            &bidi,
            &context,
            include_str!("contracts/unhandled-rejections.js"),
        )
        .await?;
        assert_eq!(rejections, 0, "connected-media: unhandled completion");
        navigate(&bidi, &context, fixture.url("tests/uniffi-fixture.html")).await?;
        let _: () = evaluate_json(&bidi, &context, LOAD).await?;
        lite::witness(
            &bidi,
            &context,
            &destination,
            &lite_endpoint,
            expires_at,
            include_str!("contracts/lite-agent-smoke.js"),
        )
        .await?;
        let source_room = RoomId::new("react-native-source")?;
        let publisher_token = mint_development_token(
            &source_room,
            &ParticipantId::new("native-publisher")?,
            expires_at,
        )?;
        let receiver_token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(serde_json::json!([
                {"rooms":["react-native-receiver"],"allow":["join"]},
                {"rooms":[source_room.as_str()],"allow":["subscribe"]}
            ]))?,
            "react-receiver",
            expires_at,
        )?;
        let catalog_token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(serde_json::json!([
                {"rooms":[source_room.as_str()],"allow":["join", "discover"]}
            ]))?,
            "react-catalog-observer",
            expires_at,
        )?;
        let metadata_token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(serde_json::json!([
                {"rooms":[source_room.as_str()],"allow":["join", "publish"]}
            ]))?,
            "react-metadata-publisher",
            expires_at,
        )?;
        let react = StaticServer::start(
            std::env::var_os("PULSEBEAM_REACT_FIXTURE_ROOT")
                .ok_or("missing React fixture assets")?,
        )
        .await?;
        let generated_react = StaticServer::start(
            std::env::var_os("PULSEBEAM_GENERATED_REACT_FIXTURE_ROOT")
                .ok_or("missing generated React fixture assets")?,
        )
        .await?;
        let mut producer = tokio::process::Command::new(
            std::env::var_os("PULSEBEAM_FOREIGN_SMOKE").ok_or("missing Python producer fixture")?,
        )
        .arg("--publish")
        .arg(destination.endpoint())
        .arg(publisher_token)
        .arg(source_room.as_str())
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD")
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
        let config = serde_json::json!({
            "endpoint": destination.endpoint(),
            "token": receiver_token.token,
            "room": "react-native-receiver",
            "sourceRoom": source_room.as_str(),
            "catalogToken": catalog_token.token,
        });
        let received = async {
            navigate(&bidi, &context, react.url("index.html")).await?;
            let result: serde_json::Value = evaluate_json(
                &bidi,
                &context,
                &format!("import('./main.js').then(module => module.receiveNative({config}))"),
            )
            .await?;
            for field in ["video", "data", "wasm"] {
                assert_eq!(result[field], true, "installed Python to React: {field}");
            }
            let catalog_config = serde_json::json!({
                "endpoint": destination.endpoint(),
                "token": catalog_token.token,
                "publisherToken": metadata_token.token,
                "room": source_room.as_str(),
            });
            let catalog: bool = evaluate_json(
                &bidi,
                &context,
                &format!(
                    "import('./main.js').then(module => module.observeCatalog({catalog_config}))"
                ),
            )
            .await?;
            assert!(catalog, "real React catalog consumer and final state");
            navigate(&bidi, &context, generated_react.url("index.html")).await?;
            let decoded: bool = evaluate_json(
                &bidi,
                &context,
                &format!("import('./main.js').then(module => module.receiveGenerated({config}))"),
            )
            .await?;
            assert!(
                decoded,
                "packed generated Web handles decoded Native video in React"
            );
            navigate(&bidi, &context, fixture.url("tests/uniffi-fixture.html")).await?;
            let generated_contract = include_str!("contracts/uniffi-media-contract.js");
            let ffi: serde_json::Value = evaluate_json(
                &bidi,
                &context,
                &format!("((config) => {{ return {generated_contract} }})({config})"),
            )
            .await?;
            for field in [
                "wasmLoaded",
                "initialState",
                "stableState",
                "pendingReadClosed",
                "pendingDataReadsClosed",
                "joinedAndClosed",
                "exactVideoOwner",
                "trackIdentity",
                "streamIdentity",
            ] {
                assert_eq!(ffi[field], true, "generated browser ABI: {field}");
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        }
        .await;
        use tokio::io::AsyncWriteExt as _;
        producer
            .stdin
            .take()
            .ok_or("missing producer shutdown pipe")?
            .write_all(b"stop\n")
            .await?;
        let stopped =
            tokio::time::timeout(std::time::Duration::from_secs(5), producer.wait()).await??;
        received?;
        assert!(
            stopped.success(),
            "installed Python producer failed: {stopped}"
        );
        recovery_slice(&bidi, &context, &generated_react, &destination, expires_at).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn gesture_before_media_smoke() -> TestResult<()> {
    audio_gesture("before-media").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn gesture_required_audio_smoke() -> TestResult<()> {
    audio_gesture("after-block").await
}

async fn audio_gesture(order: &str) -> TestResult<()> {
    let server = StaticServer::start(root()?).await?;
    let mut browser = capabilities()?;
    browser.add_arg("--autoplay-policy=document-user-activation-required")?;
    let start =
        include_str!("contracts/audio-gesture-start.js").replace("__GESTURE_ORDER__", order);
    run_browser_test(managed_driver(browser), |driver| async move {
        let bidi = driver.bidi().await?;
        let context = bidi.browsing_context().top_level().await?;
        navigate(&bidi, &context, server.url("tests/uniffi-fixture.html")).await?;
        let _: () = evaluate_json(&bidi, &context, LOAD).await?;
        let started: bool = evaluate_json(&bidi, &context, &start).await?;
        assert!(started);
        driver
            .find(thirtyfour::By::Id("enable-audio"))
            .await?
            .click()
            .await?;
        let passed: bool =
            evaluate_json(&bidi, &context, "globalThis.__finishAudioGesture()").await?;
        assert!(passed);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn server_restart_fences_old_agents() -> TestResult<()> {
    restart(managed_driver(capabilities()?)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn firefox_restart_fences_old_agents() -> TestResult<()> {
    use thirtyfour::{
        manager::{BrowserKind, StdioMode, WebDriverManager},
        prelude::*,
    };

    let binary = PathBuf::from(std::env::var("PULSEBEAM_FIREFOX_BINARY")?).canonicalize()?;
    let driver = PathBuf::from(std::env::var("PULSEBEAM_GECKODRIVER_BINARY")?).canonicalize()?;
    let mut browser = DesiredCapabilities::firefox();
    browser.set_firefox_binary(&binary.to_string_lossy())?;
    // Firefox gathers only the default route without media permission.
    // The test destination advertises loopback; never use a real microphone.
    browser.set_browser_option(
        "prefs",
        serde_json::json!({
            "media.peerconnection.ice.loopback": true,
            "permissions.default.microphone": 1,
            "media.navigator.streams.fake": true,
        }),
    )?;
    browser.set_headless()?;
    browser.enable_bidi()?;
    let manager = WebDriverManager::builder()
        .driver_binary(BrowserKind::Firefox, driver)
        .stdio(StdioMode::Inherit)
        .offline()
        .build();
    restart(manager.launch(browser)).await
}

async fn restart(
    session: impl Future<Output = thirtyfour::error::WebDriverResult<thirtyfour::WebDriver>>,
) -> TestResult<()> {
    let destination = DestinationServer::start().await?;
    let address = destination.address();
    let server = StaticServer::start(root()?).await?;
    let room = RoomId::new("web-adapter-restart")?;
    let expires_at = authorization_expiry()?;
    let sender = mint_development_token(&room, &ParticipantId::new("publisher")?, expires_at)?;
    let receiver = mint_development_token(&room, &ParticipantId::new("subscriber")?, expires_at)?;
    let start = include_str!("contracts/server-restart-start.js")
        .replace("__DESTINATION_ENDPOINT__", &destination.endpoint())
        .replace("__SENDER_TOKEN__", &sender)
        .replace("__RECEIVER_TOKEN__", &receiver);
    run_browser_test(session, |driver| async move {
        let bidi = driver.bidi().await?;
        let context = bidi.browsing_context().top_level().await?;
        navigate(&bidi, &context, server.url("tests/uniffi-fixture.html")).await?;
        let _: () = evaluate_json(&bidi, &context, LOAD).await?;
        let before: serde_json::Value = evaluate_json(&bidi, &context, &start).await?;
        assert_eq!(before.get("initial"), Some(&serde_json::json!([1])));
        drop(destination);
        let _restarted = DestinationServer::bind(address).await?;
        let fenced: bool = evaluate_json(
            &bidi,
            &context,
            include_str!("contracts/server-restart-finish.js"),
        )
        .await?;
        assert!(fenced);
        let fresh: serde_json::Value = evaluate_json(&bidi, &context, &start).await?;
        assert_eq!(fresh.get("initial"), Some(&serde_json::json!([1])));
        let closed: bool = evaluate_json(
            &bidi,
            &context,
            "(async () => { const { sender, receiver, stream, pumping } = globalThis.__serverRestart; await stream.close(); await pumping; await Promise.all([sender.close(), receiver.close()]); delete globalThis.__serverRestart; return true; })()",
        ).await?;
        assert!(closed);
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    Ok(())
}
