#[path = "support/destination.rs"]
mod destination;
mod support;

use destination::DestinationServer;
use pulsebeam_core::identity::{ParticipantId, RoomId};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use support::{
    StaticServer, TestResult, capabilities, evaluate_json, managed_driver, mint_development_token,
    navigate,
};
use thirtyfour::{
    bidi::{BiDi, BrowsingContextId, modules::browsing_context::CreateType},
    prelude::*,
    testing::run_browser_test,
};
use tokio::time::{Instant, sleep};

fn fixture(name: &str) -> TestResult<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing Meet fixture {name}").into())
}

async fn control(driver: &WebDriver, selector: &str) -> WebDriverResult<WebElement> {
    driver
        .query(By::Css(selector))
        .wait(Duration::from_secs(8), Duration::from_millis(50))
        .first()
        .await
}

async fn sample_spotlight(
    bidi: &BiDi,
    context: &BrowsingContextId,
    source: &str,
) -> TestResult<String> {
    let png = bidi
        .browsing_context()
        .capture_screenshot(context.clone())
        .await?;
    let expression = format!(
        "meetSpotlight.sample({}, {})",
        json!(png.data),
        json!(source)
    );
    evaluate_json(bidi, context, &expression).await
}

async fn observe_displayed_spotlight(
    bidi: &BiDi,
    context: &BrowsingContextId,
    source: &str,
) -> TestResult<()> {
    let _: () = evaluate_json(bidi, context, "meetSpotlight.reset()").await?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(8))
        .ok_or("spotlight test deadline overflow")?;
    loop {
        let state = sample_spotlight(bidi, context, source).await?;
        if state == "advancing" {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("displayed {source} spotlight did not advance: {state}").into());
        }
        sleep(Duration::from_millis(75)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn meet_spotlight_advances_the_selected_source_and_retires_the_old_one() -> TestResult<()> {
    let destination = DestinationServer::start(|node| node).await?;
    let meet = StaticServer::start(fixture("PULSEBEAM_MEET_EXPORT_ROOT")?).await?;
    let publishers = StaticServer::start(fixture("PULSEBEAM_WEB_FIXTURE_ROOT")?).await?;
    let publisher_script = fs::read_to_string(fixture("PULSEBEAM_MEET_PUBLISHERS")?)?;
    let spotlight_script = fs::read_to_string(fixture("PULSEBEAM_MEET_SPOTLIGHT")?)?;
    let room = RoomId::new("meet-spotlight")?;
    let expires_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .checked_add(600)
        .ok_or("test authorization expiry overflow")?;
    let token = |participant| -> TestResult<String> {
        mint_development_token(&room, &ParticipantId::new(participant)?, expires_at)
    };
    let endpoint = destination.endpoint();
    let viewer = token("viewer")?;
    let publisher_config = json!({
        "endpoint": endpoint,
        "room": room.as_str(),
        "tokens": { "dark": token("camera-dark")?, "bright": token("camera-bright")? },
    });
    let mut browser = capabilities()?;
    // The separate publisher tab keeps generating canvas frames while Meet is visible.
    browser.add_arg("--disable-background-timer-throttling")?;
    run_browser_test(managed_driver(browser), |driver| async move {
        let bidi = driver.bidi().await?;
        let contexts = bidi.browsing_context();
        let viewer_window = driver.window().await?;
        let viewer_context = contexts.top_level().await?;
        navigate(&bidi, &viewer_context, meet.url("index.html")).await?;
        control(&driver, "input[type='password']")
            .await?
            .send_keys(viewer)
            .await?;
        let server = control(&driver, "input[name='endpoint']").await?;
        server.send_keys(Key::Control + "a").await?;
        server.send_keys(endpoint.as_str()).await?;
        assert_eq!(server.prop("value").await?.as_deref(), Some(endpoint.as_str()));
        control(&driver, "input[name='room']")
            .await?
            .send_keys(room.as_str())
            .await?;
        control(&driver, "button[data-action='capture']")
            .await?
            .click()
            .await?;
        control(&driver, "button[type='submit']:enabled")
            .await?
            .click()
            .await?;

        let source_context = contexts.create(CreateType::Tab).await?.context;
        navigate(
            &bidi,
            &source_context,
            publishers.url("tests/uniffi-fixture.html"),
        )
        .await?;
        let started: bool = evaluate_json(
            &bidi,
            &source_context,
            &format!("(() => {{ {publisher_script}\n return startPublishers({publisher_config}); }})()"),
        )
        .await?;
        assert!(started);
        contexts.activate(viewer_context.clone()).await?;
        driver.switch_to_window(viewer_window).await?;
        let installed: bool = evaluate_json(
            &bidi,
            &viewer_context,
            &format!("(() => {{ {spotlight_script}\n return installSpotlightWitness(); }})()"),
        )
        .await?;
        assert!(installed);

        control(&driver, "button[aria-label='Spotlight camera-dark']")
            .await?
            .click()
            .await?;
        observe_displayed_spotlight(&bidi, &viewer_context, "dark").await?;
        let controls: Value =
            evaluate_json(&bidi, &viewer_context, "meetSpotlight.controls()").await?;
        assert_eq!(
            controls,
            json!({"wrong": "wrong-source", "frozen": "frozen-content"})
        );
        let _: () = evaluate_json(&bidi, &viewer_context, "meetSpotlight.obscure()").await?;
        let hidden = sample_spotlight(&bidi, &viewer_context, "dark").await?;
        let _: () = evaluate_json(&bidi, &viewer_context, "meetSpotlight.restore()").await?;
        assert_eq!(
            hidden, "wrong-source",
            "transparent video must fail the viewport oracle"
        );
        control(&driver, "button[aria-label='Spotlight camera-bright']")
            .await?
            .click()
            .await?;
        observe_displayed_spotlight(&bidi, &viewer_context, "bright").await?;
        let predecessor_live: bool = evaluate_json(
            &bidi,
            &viewer_context,
            "meetSpotlight.observePredecessor('camera-dark')",
        )
        .await?;
        assert!(predecessor_live);
        let _: () = evaluate_json(&bidi, &source_context, "stopMeetPublishers.dark()").await?;
        let _: () = evaluate_json(
            &bidi,
            &viewer_context,
            "meetSpotlight.awaitRetirement('camera-dark')",
        )
        .await?;
        observe_displayed_spotlight(&bidi, &viewer_context, "bright").await?;
        let _: () = evaluate_json(&bidi, &source_context, "stopMeetPublishers.bright()").await?;
        println!("Meet displayed both advancing sources, rejected wrong/frozen/transparent evidence, and observed retirement of the first remote track");
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await?;
    Ok(())
}
