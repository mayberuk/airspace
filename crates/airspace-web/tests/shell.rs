mod support;

use airspace_proto::{ProfileSource, StartsHold};
use airspace_web::html::Html;
use airspace_web::pages::{Ctx, Page, Reach, Region, Snapshot, Tab, shell, states};

fn ctx() -> Ctx {
    Ctx {
        now: "2026-12-11T20:52:19Z".parse().unwrap(),
        zone: jiff::tz::TimeZone::get("America/Chicago").unwrap(),
        reach: Reach {
            bound: vec![],
            lan_on: false,
        },
        config_path: "machine.toml".into(),
        host: None,
    }
}

fn snapshot() -> Snapshot {
    Snapshot {
        status: support::status_fixture(),
        profiles: support::profiles_fixture(),
    }
}

fn page(tab: Tab) -> Page {
    Page {
        tab,
        title: "Example <title>".into(),
        regions: vec![Region {
            id: "example".into(),
            html: Html::raw(r#"<section data-region="example">Ready</section>"#),
        }],
    }
}

#[test]
fn every_tab_marks_only_its_own_link_and_keeps_the_shell() {
    for (tab, path, label) in [
        (Tab::Now, "/", "Now"),
        (Tab::Gates, "/gates", "Gates"),
        (Tab::Profiles, "/profiles", "Profiles"),
        (Tab::History, "/history", "History"),
    ] {
        let html = shell::document(&page(tab), &snapshot(), &ctx()).to_string();
        assert_eq!(html.matches(r#"aria-current="page""#).count(), 1);
        assert!(html.contains(&format!(
            r#"<a href="{path}" aria-current="page">{label}</a>"#
        )));
        for (path, label) in [
            ("/", "Now"),
            ("/gates", "Gates"),
            ("/profiles", "Profiles"),
            ("/history", "History"),
        ] {
            assert!(html.contains(&format!(r#"<a href="{path}""#)));
            assert!(html.contains(&format!(">{label}</a>")));
        }
        assert!(html.contains(r#"<span class="host">workstation</span>"#));
        assert!(html.contains(r#"<svg class="mark""#));
        assert!(html.contains(r#"<footer class="echo""#));
        let command = match tab {
            Tab::Now | Tab::Gates => "aspc status",
            Tab::Profiles => "aspc profile list",
            Tab::History => "aspc report --days 7",
        };
        assert!(html.contains(&format!(
            r#"<code data-echo data-default="{command}">{command}</code>"#
        )));
        assert!(html.contains(r#"<section data-region="example">Ready</section>"#));
        assert!(html.contains("<title>Example &lt;title&gt;</title>"));
    }
}

#[test]
fn login_document_has_unlock_and_embedded_asset_links() {
    let html = shell::login(false).to_string();
    assert!(html.starts_with(r#"<!doctype html><html lang="en" class="as">"#));
    assert!(html.contains(r#"aria-label="Token" placeholder="aspc dashboard token""#));
    assert!(html.contains(r#"method="post" action="/login""#));
    assert!(html.contains(">Unlock</button>"));
    for url in [
        "/assets/app.css",
        "/assets/app.js",
        "/favicon.svg",
        "/apple-touch-icon.png",
    ] {
        assert!(html.contains(&format!("\"{url}\"")));
    }
}

#[test]
fn hold_switch_and_active_profile_follow_status_even_when_idle() {
    let mut snapshot = snapshot();
    snapshot.status.running.clear();
    snapshot.status.queued.clear();
    for (starts, checked, op, command) in [
        (None, "false", "hold_starts", "aspc hold starts"),
        (
            Some(StartsHold { until: None }),
            "true",
            "release_starts",
            "aspc release starts",
        ),
        (
            Some(StartsHold {
                until: Some("2026-12-11T21:40:00Z".into()),
            }),
            "true",
            "release_starts",
            "aspc release starts",
        ),
    ] {
        snapshot.status.holds.starts = starts;
        let region = shell::header(&snapshot, &ctx());
        assert_eq!(region.id, "header");
        let html = region.html.as_str();
        assert!(html.contains(&format!(r#"role="switch" aria-checked="{checked}""#)));
        assert!(html.contains(&format!(r#"data-op="{op}""#)));
        assert!(html.contains(&format!(r#"data-cmd="{command}""#)));
        assert!(html.contains("Hold new starts"));
        assert!(html.contains("<em>in use · default</em>"));
        assert!(!html.contains("profile-note"));
    }
    snapshot.status.profile.name = "<gaming>".into();
    snapshot.status.profile.source = ProfileSource::Set;
    snapshot.status.profile.until = Some("2026-12-11T21:40:00Z".into());
    let html = shell::header(&snapshot, &ctx()).html.to_string();
    assert!(html.contains("&lt;gaming&gt;"));
    assert!(html.contains(r#"<span class="profile-note">until 15:40</span>"#));
    assert!(!html.contains("in use"));
    snapshot.status.profile.until = Some("invalid".into());
    assert!(
        !shell::header(&snapshot, &ctx())
            .html
            .as_str()
            .contains("profile-note")
    );
}

#[test]
fn profile_menu_lists_all_options_and_write_controls_have_commands() {
    let snapshot = snapshot();
    let html = shell::document(&page(Tab::Now), &snapshot, &ctx()).to_string();
    assert_eq!(html.matches(r#"data-op="profile_use""#).count(), 3);
    for (name, ratio, margin) in [
        ("desk", "30/32", "4.2 GiB"),
        ("gaming", "12/32", "8 GiB"),
        ("away", "32/32", "2 GiB"),
    ] {
        assert!(html.contains(&format!("aspc profile use {name}")));
        assert!(html.contains(&format!(">{ratio}</span> · {margin}")));
    }
    for label in ["∞", "1 h", "2 h", "Until…", "Hold threads…"] {
        assert!(html.contains(&format!(">{label}<")));
    }
    assert!(html.contains(r#"type="time" name="until""#));
    let controls: Vec<_> = html
        .split('<')
        .filter_map(|part| part.split('>').next())
        .filter(|tag| tag.contains("data-op="))
        .collect();
    assert_eq!(controls.len(), 5);
    for control in controls {
        assert!(control.contains("data-cmd="), "{control}");
        assert!(control.contains("data-write"), "{control}");
        assert!(control.contains("data-args="), "{control}");
    }
    let hold = html
        .split('<')
        .find(|tag| tag.contains(r#"data-op="hold_threads""#))
        .unwrap();
    assert!(hold.contains("aspc hold threads"));
    for name in ["purpose", "threads", "for_ms", "until"] {
        assert!(html.contains(&format!(r#"name="{name}""#)));
    }
}

#[test]
fn an_empty_profile_list_keeps_the_active_profile_and_hold_form() {
    let mut snapshot = snapshot();
    snapshot.profiles.profiles.clear();
    let html = shell::header(&snapshot, &ctx()).html.to_string();
    assert_eq!(html.matches(r#"data-op="profile_use""#).count(), 0);
    assert_eq!(html.matches(r#"data-op="hold_threads""#).count(), 1);
    assert!(html.contains(r#"<span class="profile-name">desk</span><svg"#));
    assert!(!html.contains("in use"));
}

#[test]
fn offline_and_missing_states_derive_their_own_text() {
    let context = ctx();
    let last = "2026-12-11T20:52:05Z".parse().unwrap();
    let html = states::lost_contact(&context, Some(last)).to_string();
    assert!(html.contains("Offline · 14 s"));
    assert!(html.contains("last reading 14:52:05 · retrying"));
    let future = "2026-12-11T20:52:20Z".parse().unwrap();
    assert!(
        states::lost_contact(&context, Some(future))
            .as_str()
            .contains("Offline · 0 s")
    );
    assert!(
        states::lost_contact(&context, None)
            .as_str()
            .contains(">Offline</strong>")
    );
    let html = states::not_found("<missing>").to_string();
    assert!(html.contains("<strong>Not found</strong> · &lt;missing&gt;"));
    assert!(html.contains(r#"<a href="/">Now</a>"#));
}

#[test]
fn browser_controls_and_contact_transitions() {
    use std::process::{Command, Stdio};

    let browser =
        std::env::var_os("AIRSPACE_TEST_CHROME").unwrap_or_else(|| "google-chrome".into());
    let scratch = tempfile::tempdir().unwrap();
    let document = shell::document(&page(Tab::Now), &snapshot(), &ctx()).to_string();
    let html = document
        .replace(r#"<link rel="stylesheet" href="/assets/app.css">"#,
            &format!("<style>{}</style>", include_str!("../assets/css/base.css")))
        .replace(r#"<script src="/assets/app.js" defer></script>"#, "")
        .replace("</body>", &format!(
            "<script>{BROWSER_SETUP}</script><script>{}</script><script>{BROWSER_CASES}</script></body>",
            include_str!("../assets/js/base.js"),
        ));
    let file = scratch.path().join("shell.html");
    std::fs::write(&file, html).unwrap();
    let output = Command::new(browser)
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-background-networking",
            "--no-first-run",
            "--dump-dom",
            "--virtual-time-budget=1000",
        ])
        .arg(format!(
            "--user-data-dir={}",
            scratch.path().join("chrome").display()
        ))
        .arg(format!("file://{}?step=unit&shard=1", file.display()))
        .env("AIRSPACE_STATE_DIR", scratch.path().join("state"))
        .env("AIRSPACE_SOCKET", scratch.path().join("socket"))
        .env("AIRSPACE_CONFIG", scratch.path().join("config"))
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::env::var_os("AIRSPACE_TEST_CHROME").is_none() =>
        {
            eprintln!("browser assertions require Google Chrome or AIRSPACE_TEST_CHROME");
            return;
        }
        output => output.unwrap(),
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dom = String::from_utf8(output.stdout).unwrap();
    assert!(
        dom.contains(r#"data-verified="pass""#),
        "{}",
        dom.lines()
            .find(|line| line.contains("data-verified="))
            .unwrap_or(&dom)
    );
}

const BROWSER_SETUP: &str = r"
const sent = [], timers = [], copies = [];
localStorage.setItem('airspace.token', 'old-browser-token');
let feed, reply, tick, now = Date.parse('2026-12-11T20:52:19Z');
Date.now = () => now;
class TestFeed extends EventTarget {
  constructor(url) { super(); this.url = url; feed = this; }
  close() { this.closed = true; }
  send(name, data) { this.dispatchEvent(new MessageEvent(name, {data: JSON.stringify(data)})); }
}
window.EventSource = TestFeed;
window.setInterval = callback => { tick = callback; };
window.setTimeout = (callback, delay) => { timers.push({callback, delay}); };
Object.defineProperty(navigator, 'clipboard', {value: {writeText: async text => { copies.push(text); }}});
window.fetch = (url, options) => {
  sent.push([url, options.method, options.headers['Content-Type'], JSON.parse(options.body)]);
  return typeof reply === 'number' ? Promise.resolve({status: reply, ok: reply < 300, json: async () => ({})}) : reply;
};
";

const BROWSER_CASES: &str = r#"
window.addEventListener("load", () => (async () => {
  const find = selector => document.querySelector(selector);
  const root = document.documentElement;
  const check = (actual, expected, name) => {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) throw new Error(name + ': ' + JSON.stringify(actual));
  };
  const submit = form => form.dispatchEvent(new SubmitEvent('submit', {bubbles: true, cancelable: true, submitter: form.querySelector('button[type=submit]')}));
  const flush = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };
  const sample = '2026-12-11T20:52:05Z';
  const region = (html, id = 'example') => feed.send('regions', {sampled_at: sample, regions: [{id, html}]});
  const settler = () => region('<section data-region="unchanged"></section>', 'unchanged');
  const assertPost = (op, body) => check(sent.at(-1), ['/api/' + op, 'POST', 'application/json', body], op);
  const toast = text => {
    const item = [...find('[data-toasts]').children].find(el => el.textContent.includes(text));
    check(item?.textContent.includes(text), true, text);
    const expiry = timers.filter(timer => timer.delay === 5000).at(-1);
    check(expiry?.delay, 5000, 'toast lifetime');
    expiry.callback();
    check(item.isConnected, false, 'toast removed');
  };

  check(localStorage.getItem('airspace.token'), null, 'old browser token removed');
  const url = new URL(feed.url, 'http://localhost');
  check(url.pathname, '/events', 'event endpoint');
  check(url.searchParams.get('view'), location.pathname, 'rendered view subscription');
  check([url.searchParams.get('step'), url.searchParams.get('shard')], ['unit', '1'], 'view selection forwarded');
  check(find('[data-region=example]').textContent, 'Ready', 'server region visible before stream');
  root.style.inlineSize = '390px';
  check(getComputedStyle(find('.brand .host')).display, 'none', 'phone hides the host label');
  check(getComputedStyle(find('.echo')).display, 'none', 'phone hides the echo bar');
  check(getComputedStyle(find('.tabs')).order, '3', 'phone moves tabs to their own row');
  root.style.removeProperty('inline-size');
  const hold = find('[role=switch]');
  hold.dispatchEvent(new MouseEvent('mouseover', {bubbles: true}));
  check(find('[data-echo]').textContent, 'aspc hold starts', 'hover echo');
  hold.focus();
  check(find('[data-echo]').textContent, 'aspc hold starts', 'focus echo');

  find('[data-menu-toggle]').click();
  check(find('[data-menu]').hidden, false, 'menu opens');
  const firstProfile = find('form[data-op=profile_use] button[type=submit]');
  firstProfile.focus();
  check(document.activeElement === firstProfile, true, 'profile button is focusable');
  check(find('[data-echo]').textContent, 'aspc profile use desk', 'keyboard focus takes precedence');
  document.dispatchEvent(new KeyboardEvent('keydown', {key: 'Escape', bubbles: true}));
  check([find('[data-menu]').hidden, document.activeElement === find('[data-menu-toggle]')], [true, true], 'escape dismisses and restores focus');
  find('[data-menu-toggle]').click();
  find('main').click();
  check(find('[data-menu]').hidden, true, 'outside dismisses menu');

  find('[data-menu-toggle]').click();
  const gaming = find('form[data-op=profile_use]:nth-of-type(2)');
  for (const [label, duration, payload] of [
    ['∞', null, {}], ['1 h', '3600000', {for_ms: 3600000}],
    ['2 h', '7200000', {for_ms: 7200000}], ['Until…', 'until', {until: '15:40'}],
  ]) {
    const profileDuration = find('#profile-duration');
    const option = [...profileDuration.querySelectorAll('[data-duration]')].find(button => button.textContent === label);
    option.click();
    check(profileDuration.querySelector('[name=for_ms]').value, duration === 'until' ? '' : duration || '', 'selected duration');
    if (duration === 'until') {
      const count = sent.length;
      submit(gaming);
      check(sent.length, count, 'missing until blocks the write');
      profileDuration.querySelector('[name=until]').value = '15:40';
    }
    reply = 200;
    submit(gaming);
    assertPost('profile_use', {name: 'gaming', ...payload});
    await flush();
    settler();
  }
  const holdThreads = find('form[data-op=hold_threads]');
  holdThreads.querySelector('[name=purpose]').value = 'build';
  holdThreads.querySelector('[name=threads]').value = '8';
  submit(holdThreads);
  assertPost('hold_threads', {purpose: 'build', threads: 8, for_ms: 3600000});
  await flush();
  settler();
  holdThreads.querySelector('[data-duration=until]').click();
  holdThreads.querySelector('[name=until]').value = '15:40';
  submit(holdThreads);
  assertPost('hold_threads', {purpose: 'build', threads: 8, until: '15:40'});
  await flush();
  settler();

  const example = `<section data-region="example"><time datetime="2026-12-11T20:52:00Z" data-tick>19s</time>
    <button id="copy" data-copy="literal &lt;value&gt;">Copy</button>
    <button id="cancel" type="button" data-write data-op="cancel" data-args='{"id":"g-a210"}' data-cmd="aspc cancel g-a210">Cancel</button>
    <button id="step" type="button" data-write data-op="limit" data-args='{"id":"g-a210","threads":4}' data-step="1" data-key="threads" data-cmd="aspc limit g-a210 5">More</button>
    <button id="min" type="button" data-write data-op="limit" data-args='{"id":"g-a210","threads":1}' data-step="-1" data-key="threads" data-cmd="aspc limit g-a210 0">Fewer</button>
    <button id="bad" type="button" data-write data-op="limit" data-args='null' data-cmd="aspc limit g-a210 1">Bad</button></section>`;
  region(example);
  check(find('[data-region=example]').textContent.includes('Ready'), false, 'swaps region outer HTML');
  find('#copy').click();
  find('#copy').dispatchEvent(new KeyboardEvent('keydown', {key: 'c', bubbles: true}));
  check(copies, ['literal <value>', 'literal <value>'], 'click and c copy exact text');
  check(sent.length, 6, 'copy never posts');
  tick();
  check(find('time').textContent, '19s', 'initial elapsed');
  now += 1000; tick();
  check(find('time').textContent, '20s', 'live tick');
  feed.send('contact', {state: 'lost', since: sample});
  now += 1000; tick();
  check(find('[data-offline-label]').textContent, 'Offline · 16 s', 'offline elapsed');
  check(find('[data-offline-last]').textContent, 'last reading 14:52:05 · retrying', 'offline daemon clock');
  check(find('time').textContent, '20s', 'offline freezes elapsed');
  feed.send('contact', {state: 'ok', since: sample});
  check(find('[data-offline]').hidden, true, 'contact recovery hides banner');
  tick();
  check(find('time').textContent, '21s', 'contact recovers elapsed');
  feed.dispatchEvent(new Event('error'));
  check(find('[data-offline-label]').textContent, 'Offline · 16 s', 'EventSource error uses last sample');
  settler();
  check(find('[data-offline]').hidden, true, 'first reconnect reading clears banner');

  reply = 200;
  find('#step').click();
  assertPost('limit', {id: 'g-a210', threads: 5});
  await flush();
  const currentFeed = feed;
  timers.find(timer => timer.delay === 2500).callback();
  check(currentFeed.closed, true, 'unchanged server regions request a full reading');
  const previousStep = find('#step');
  region(example);
  check(find('#step') === previousStep, true, 'identical reconnect keeps existing nodes');
  check(find('#step').disabled, false, 'fresh reading reenables stepper');
  const postCount = sent.length;
  find('#min').click();
  find('#bad').click();
  check(sent.length, postCount, 'invalid and out-of-range arguments never post');
  toast('Invalid control');
  feed.send('toast', {html: '<div>g-a210 passed · 3m 02s</div>'});
  toast('g-a210 passed · 3m 02s');
  const cancel = find('#cancel');
  for (const status of [409, 504, 'network']) {
    reply = typeof status === 'number' ? status : Promise.reject(new Error('offline'));
    cancel.click();
    assertPost('cancel', {id: 'g-a210'});
    check(cancel.disabled, true, 'in flight');
    const count = sent.length;
    cancel.click();
    check(sent.length, count, 'duplicate press does not post');
    await flush();
    toast(status === 409 ? 'g-a210 cancel too late' : 'No answer');
    check(cancel.disabled, true, 'settled by reading');
    settler();
    check(cancel.disabled, false, 'reading settles');
  }
  reply = Promise.resolve({status: 400, ok: false, json: async () => ({message: 'Invalid duration'})});
  cancel.click();
  await flush();
  toast('Invalid duration');
  root.dataset.verified = 'pass';
})().catch(error => { document.documentElement.dataset.verified = error.message; }));
"#;
