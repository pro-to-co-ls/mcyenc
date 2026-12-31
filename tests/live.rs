//! Against the real Usenet, with the saved login. Only `make test-live` runs
//! it: what it posts cannot be removed.

mod common;

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::download::unpack;
use mcyenc::config::{self, Config};
use mcyenc::dirs::{self, Env};
use mcyenc::events::Summary;
use mcyenc::ident::{self, Identity};
use mcyenc::log::Log;
use mcyenc::nntp::{self, Article, Conn, Timing};
use mcyenc::run::{self, Setup};
use mcyenc::yenc::{Part, encode};
use nzb_rs::Nzb;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const GROUP: &str = "alt.binaries.test";

/// The folder that is uploaded. Its name is only in the archive.
const FOLDER: &str = "Live test";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "posts to Usenet, run it with `make test-live`"]
async fn live() {
    let is_asked = is_asked(env::var_os("MCYENC_LIVE").as_deref());
    assert!(is_asked, "posts to Usenet: run it with make test-live");
    // Before anything is posted.
    let has_tools = common::par2().is_some() && common::seven_zip().is_some();
    assert!(has_tools, "par2 and 7zz have to be installed");
    let mut config = saved_config();
    config.post.groups = vec![GROUP.to_owned()];

    ask_about_one_article(&config).await;

    let dir = tempfile::tempdir().expect("a folder");
    let at = |name: &str| dir.path().join(name);
    for name in ["media", "nzb", "fetched", "unpacked"] {
        fs::create_dir(at(name)).expect("a folder");
    }
    let source = at("media").join(FOLDER);
    fs::create_dir(&source).expect("the folder to upload");
    let bytes = random(1_000_000);
    fs::write(source.join("random.bin"), &bytes).expect("the file to upload");

    let setup = Setup {
        config: config.clone(),
        parent: at("media"),
        destination: at("nzb"),
        staging: at("staging"),
        state: at("state"),
        config_folder: at("config"),
        tls: nntp::tls(),
        timing: Timing::default(),
        free_space: Arc::new(|folder| fs4::available_space(folder)),
        log: Log::discard(),
    };
    let started = Instant::now();
    let summary = run::run(setup, Arc::new(|_| {}), CancellationToken::new()).await;
    let expected = Summary {
        uploaded: 1,
        ..Summary::default()
    };
    assert_eq!(summary, expected);
    println!("uploaded and checked in {:.1?}", started.elapsed());

    let nzb = fs::read_dir(at("nzb")).expect("the NZB folder");
    let mut files = nzb.map(|entry| entry.expect("an entry").path());
    let file = files.find(|file| file.extension().is_some_and(|kind| kind == "nzb"));
    let text = fs::read_to_string(file.expect("an NZB")).expect("an NZB");
    let nzb = Nzb::parse(text).expect("an NZB");
    let mut conn = connect(&config).await;
    for segment in nzb.files.iter().flat_map(|file| &file.segments) {
        let id = &segment.message_id;
        let body = conn.body(id).await.expect("an answer to BODY");
        let body = body.unwrap_or_else(|| panic!("the server does not have {id}"));
        yenc::DecodeOptions::new(at("fetched"))
            .decode_stream(&body[..])
            .expect("a yEnc part");
    }
    conn.quit().await;

    let password = &nzb.meta.passwords[0];
    assert!(unpack(&at("fetched"), password, &at("unpacked")));
    let unpacked = fs::read(at("unpacked").join(FOLDER).join("random.bin"));
    assert!(unpacked.expect("the file") == bytes, "the bytes differ");
    println!("downloaded, verified and unpacked");
}

/// `cargo test -- --ignored` runs every ignored test, and somebody who types
/// it may be after another one.
fn is_asked(variable: Option<&OsStr>) -> bool {
    variable.is_some_and(|value| value == "1")
}

#[test]
fn only_when_asked() {
    assert!(is_asked(Some("1".as_ref())));
    for other in [None, Some(""), Some("0"), Some("11")] {
        assert!(!is_asked(other.map(OsStr::new)), "{other:?}");
    }
}

/// The login a user saved, or a plain failure.
fn saved_config() -> Config {
    let dirs = dirs::resolve(&Env::from_process()).unwrap_or_else(|error| panic!("{error}"));
    let file = dirs.config.join("config.toml");
    let saved = config::load(&file);
    let saved = saved.unwrap_or_else(|error| panic!("{}: {error}", file.display()));
    let Some(config) = saved.filter(Config::has_server) else {
        panic!("no login in {}: start mcyenc once", file.display());
    };
    config
}

async fn connect(config: &Config) -> Conn {
    let server = run::server(config, Timing::default());
    let conn = Conn::connect(&server, nntp::tls()).await;
    conn.unwrap_or_else(|error| panic!("{}: {error}", server.host))
}

/// Posts one small article and prints what only a real server can say: what
/// it answers to an article without `Date`, when `STAT` finds it, and what it
/// answers to an ID it already has.
async fn ask_about_one_article(config: &Config) {
    let identity = Identity::random(&mut fill);
    let name = format!("{}.bin", identity.hash);
    let data = random(1_000);
    let article = Article {
        from: identity.poster,
        groups: config.post.groups.clone(),
        subject: ident::subject(&identity.hash, 1, 1, &name, 1, 1),
        message_id: ident::message_id(&identity.secret, 1, 1, 1),
        body: encode(&Part {
            name: &name,
            file_size: data.len() as u64,
            number: 1,
            total: 1,
            offset: 0,
            data: &data,
        }),
    };
    let mut conn = connect(config).await;
    let reply = conn.post(&article).await.expect("an answer to POST");
    println!("without Date: {}", reply.line);
    assert_eq!(reply.code, 240);

    let posted = Instant::now();
    while !conn.stat(&article.message_id).await.expect("an answer") {
        assert!(posted.elapsed() < Duration::from_secs(60), "not found");
        sleep(Duration::from_millis(200)).await;
    }
    println!("found by STAT after {:.1?}", posted.elapsed());

    let reply = conn.post(&article).await.expect("an answer to POST");
    println!("the same ID again: {}", reply.line);
    conn.quit().await;
}

fn random(size: usize) -> Vec<u8> {
    let mut bytes = vec![0; size];
    fill(&mut bytes);
    bytes
}

fn fill(bytes: &mut [u8]) {
    getrandom::fill(bytes).expect("random bytes");
}
