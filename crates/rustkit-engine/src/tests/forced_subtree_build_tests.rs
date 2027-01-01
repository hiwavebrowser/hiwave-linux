//! FORCED-SUBTREE-BUILD: a geometry read after an insert styles and builds the written subtrees
//! and their ancestors, not the page (microsoft trigger map #2925: 121 forced builds walked
//! about 460 elements each where the writes reached a median of 22). The layout pass stays whole;
//! what a forced build charges the script budget (`forced_layout_elements`) is what it walked.
//! Chrome 148 values: docs/diagnostics/2026-12-07/forced-subtree-build/.
//!
//! The splice is `RUSTKIT_RETAINED_STYLES=boxes`'s (option (a), #2927): the tests run in that mode.

use super::*;

const SCRIPT: &str = include_str!("../../../../docs/diagnostics/2026-12-07/forced-subtree-build/script.js");

/// What the two forced builds (the two inserts) are charged: each styles the box, the inserted
/// `p`, its sibling (`.a + p`) and the ancestors (about 7), and lays out the whole tree, charged at
/// 1/8 of an element per box (about 26): about 66 in all, where two full builds charge 413.
const MOST_WALKED: u64 = 80;

fn read(engine: &mut Engine, view: EngineViewId, expr: &str) -> String {
    let value = engine.execute_script(view, &format!("String({expr})")).unwrap();
    value.strip_prefix("String(\"").and_then(|v| v.strip_suffix("\")")).unwrap_or(&value).to_string()
}

fn run(page: &str, root: &str) -> (String, u64, u64) {
    set_retained_styles_for_test(Some(RetainedStyles::Boxes));
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine.create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 200 }).expect("view");
    engine.load_html(view, page).expect("load_html");
    let forced = engine.relayout_stats(view).unwrap().forced_layouts;
    let walked = forced_layout_elements();
    engine.execute_script(view, &format!("var ROOT = {root};\n{SCRIPT}")).unwrap();
    let walked = forced_layout_elements().wrapping_sub(walked);
    let forced = engine.relayout_stats(view).unwrap().forced_layouts - forced;
    set_retained_styles_for_test(None);
    (read(&mut engine, view, "window.__w"), forced, walked)
}

#[test]
fn reads_after_light_dom_inserts_build_the_written_subtrees() {
    let page = include_str!("../../../../docs/diagnostics/2026-12-07/forced-subtree-build/page-light.html");
    let (values, forced, walked) = run(page, "document");
    assert_eq!(values, "80,90,110,2100", "Chrome 148");
    assert_eq!(forced, 2, "each insert's first read lays out");
    assert!(walked <= MOST_WALKED, "the two forced builds walked {walked} elements");
}

#[test]
fn reads_after_shadow_tree_inserts_build_the_written_subtrees() {
    let page = include_str!("../../../../docs/diagnostics/2026-12-07/forced-subtree-build/page-shadow.html");
    let (values, forced, walked) = run(page, "document.getElementById('host').shadowRoot");
    assert_eq!(values, "80,90,110,2100", "Chrome 148");
    assert_eq!(forced, 2, "each insert's first read lays out");
    assert!(walked <= MOST_WALKED, "the two forced builds walked {walked} elements");
}

/// The gate's arm: under `boxes-verify` each forced splice is compared with a full build beside it,
/// and the two forced builds of each case did splice.
#[test]
fn forced_splices_match_a_full_build_under_boxes_verify() {
    for (name, page, root) in [
        ("light", include_str!("../../../../docs/diagnostics/2026-12-07/forced-subtree-build/page-light.html"), "document"),
        ("shadow", include_str!("../../../../docs/diagnostics/2026-12-07/forced-subtree-build/page-shadow.html"), "document.getElementById('host').shadowRoot"),
    ] {
        set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
        let (mismatches, spliced) = (splice_mismatches_for_test(), splices_for_test().0);
        let mut engine = Engine::new(EngineConfig::default()).expect("engine");
        let view = engine.create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 200 }).expect("view");
        engine.load_html(view, page).expect("load_html");
        engine.execute_script(view, &format!("var ROOT = {root};\n{SCRIPT}")).unwrap();
        let values = read(&mut engine, view, "window.__w");
        set_retained_styles_for_test(None);
        assert_eq!(values, "80,90,110,2100", "{name}: Chrome 148");
        assert_eq!(splice_mismatches_for_test() - mismatches, 0, "{name}: a forced splice differs from a full build");
        assert!(splices_for_test().0 - spliced >= 2, "{name}: the forced builds did not splice (last miss {:?})", splices_for_test().1);
    }
}

/// A page of 300 boxes with one `#m` to write: what the forced builds of one task walk when it
/// runs `script`.
fn walked_in_one_task(script: &str) -> u64 {
    walked_and_forced("", script).0
}

/// The same page with `extra` after `#h`: what the forced builds of one task walk, how many
/// forced layouts it ran, and how many of them spliced.
fn walked_and_forced(extra: &str, script: &str) -> (u64, u64, usize) {
    let mut body = format!("<!doctype html><body style=margin:0><div id=m style=width:10px></div><div id=h><i>light</i></div>{extra}");
    for i in 0..300 {
        body.push_str(&format!("<div class=r>{i}</div>"));
    }
    set_retained_styles_for_test(Some(RetainedStyles::Boxes));
    forced_reuse::set_mode_for_test(Some(forced_reuse::Mode::Off));
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine.create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 200 }).expect("view");
    engine.load_html(view, &body).expect("load_html");
    let forced = engine.relayout_stats(view).unwrap().forced_layouts;
    let walked = forced_layout_elements();
    let spliced = splices_for_test().0;
    engine.execute_script(view, &format!("var m = document.getElementById('m'); {script}")).unwrap();
    let walked = forced_layout_elements().wrapping_sub(walked);
    let forced = engine.relayout_stats(view).unwrap().forced_layouts - forced;
    let spliced = splices_for_test().0 - spliced;
    forced_reuse::set_mode_for_test(None);
    set_retained_styles_for_test(None);
    (walked, forced, spliced)
}

/// What a small insert and read walks in the same task after `first` and its own forced read:
/// the difference between the task with and without them.
fn walked_after(first: &str) -> u64 {
    let read = format!("{first} m.offsetWidth;");
    let both = format!("{read} var p = document.createElement('p'); p.textContent = 'x'; m.appendChild(p); window.__w = m.offsetHeight;");
    walked_in_one_task(&both).wrapping_sub(walked_in_one_task(&read))
}

/// #2945: a burst past `MUTATION_LOG_CAP` made the log full until the frame took it, so every
/// forced read after it built the page (microsoft: 66 of 101). The forced suffix starts again at
/// each forced build that kept its tree.
#[test]
fn a_forced_read_after_a_write_burst_splices() {
    let cap = rustkit_bindings::MUTATION_LOG_CAP + 100;
    let walked = walked_after(&format!("for (var i = 0; i < {cap}; i++) m.style.width = (10 + i % 50) + 'px';"));
    assert!(walked <= MOST_WALKED, "the forced read after the burst walked {walked} elements");
}

/// #2945: a mark with no log record (`attachShadow`) made every forced read until the frame build
/// in full. Only the forced build that follows it does now.
#[test]
fn a_forced_read_after_an_unlogged_mark_splices_from_the_next_one() {
    let walked = walked_after("var d = document.createElement('div'); document.body.appendChild(d); d.attachShadow({mode: 'open'});");
    assert!(walked <= MOST_WALKED, "the forced read after the unlogged mark's walked {walked} elements");
}

/// A Lit component connecting (microsoft: 30 of 101 forced builds): `attachShadow` on a host in
/// the document, its tree's `adoptedStyleSheets`, its content appended, then a geometry read.
const CONNECT: &str = "var h = document.getElementById('h'); var r = h.attachShadow({mode: 'open'}); \
    var s = new CSSStyleSheet(); s.replaceSync(':host{display:block;width:120px} p{margin:0;height:9px}'); \
    r.adoptedStyleSheets = [s]; var p = document.createElement('p'); p.textContent = 'x'; r.appendChild(p);";

/// #2950: `attachShadow` and a shadow root's `adoptedStyleSheets` marked the page dirty with no log
/// record, so the forced read after them built the page. They are logged as a `Tree` record on the
/// host: the host's flat subtree styles and builds again, nothing else.
#[test]
fn a_forced_read_after_a_component_connects_splices() {
    let before = "m.style.width = '20px'; m.offsetWidth;";
    let walked = walked_in_one_task(&format!("{before} {CONNECT} window.__w = h.offsetWidth;"))
        .wrapping_sub(walked_in_one_task(before));
    assert!(walked <= MOST_WALKED, "the forced read after the component connected walked {walked} elements");
}

/// The same under `boxes-verify`: the splice is the full build, and the read is Chrome's.
#[test]
fn a_component_connecting_splices_like_a_full_build() {
    set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
    let mismatches = splice_mismatches_for_test();
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine.create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 200 }).expect("view");
    let splices = splices_for_test().0;
    engine
        .load_html(view, "<!doctype html><body style=margin:0><div id=m>m</div><div id=h><i>light</i></div><div>after</div>")
        .expect("load_html");
    engine
        .execute_script(view, &format!("var m = document.getElementById('m'); m.style.width = '20px'; m.offsetWidth; {CONNECT} \
            window.__w = h.offsetWidth + ',' + h.offsetHeight + ',' + h.nextElementSibling.offsetTop;"))
        .unwrap();
    let _ = engine.relayout(view);
    let mismatches = splice_mismatches_for_test() - mismatches;
    let spliced = splices_for_test().0 - splices;
    set_retained_styles_for_test(None);
    assert_eq!(read(&mut engine, view, "window.__w"), "120,9,27", "Chrome 148");
    assert!(spliced >= 2, "the forced reads spliced ({spliced})");
    assert_eq!(mismatches, 0);
}

// FORCED-EMPTY-SET (#2968): a forced read whose writes since the kept tree the dirty set places
// nowhere (a class no rule reads, a write inside a tree no build met) changes nothing laid out.
// With no roots, the splice's path was empty and its walk built every child of body: a full
// build (microsoft: 22 of 100 forced builds, about 6 ms each), then a layout of the whole tree.

/// A shadow root on the page, as microsoft's components have. Without one an unread class write
/// is a paint-only reach (C2X-ROOT-CLASS-PAINT) and the read lays out nothing at all.
const SHADOW_HOST: &str = "<div id=sh></div><script>document.getElementById('sh').attachShadow({mode: 'open'})</script>";

/// A scroller: scrolling it changes what the last forced layout read, so a read after it cannot
/// be answered from that layout.
const SCROLLER: &str = "<div id=sc style='height:20px;overflow:auto'><div style=height:200px></div></div>";

/// What the forced read after `m`'s width write and read, then `then`, is charged in one task on
/// the page with `extra`, whether it ran a forced layout of its own, and whether that spliced.
fn charged_after_first_read_on(extra: &str, then: &str) -> (u64, u64, usize) {
    let first = "m.style.width = '20px'; m.offsetWidth;";
    let (walked, forced, spliced) = walked_and_forced(extra, &format!("{first} {then}"));
    let (walked_first, forced_first, spliced_first) = walked_and_forced(extra, first);
    (walked.wrapping_sub(walked_first), forced - forced_first, spliced - spliced_first)
}

fn charged_after_first_read(then: &str) -> (u64, u64, usize) {
    charged_after_first_read_on(&format!("{SHADOW_HOST}{SCROLLER}"), then)
}

/// The precondition of these tests: with no shadow root the unread class write is paint-only and
/// the read is no forced read. If this fails, the pages above may no longer need a shadow root.
#[test]
fn with_no_shadow_root_an_unread_class_write_is_no_forced_read() {
    let (_, forced, _) = charged_after_first_read_on(SCROLLER, "m.classList.add('unread'); window.__w = m.offsetWidth;");
    assert_eq!(forced, 0, "the read after an unread class write on a page with no shadow root was forced");
}

/// An empty set styles no element: the splice takes the kept tree as it is (it was charged the
/// whole page, 300 boxes and more). The scroll keeps the read from the last layout's answer.
#[test]
fn a_forced_read_after_writes_the_set_places_nowhere_styles_nothing() {
    let (charged, forced, spliced) = charged_after_first_read(
        "document.getElementById('sc').scrollTop = 30; m.classList.add('unread'); window.__w = m.offsetWidth;",
    );
    assert_eq!(forced, 1, "the read after the unread class write is a forced read");
    assert_eq!(spliced, 1, "the read took the empty splice, not the last forced layout's answer");
    assert!(charged <= 50, "the forced read after an unread class write was charged {charged}");
}

/// The same when something the last forced layout read has changed (an element scrolled), so the
/// read is laid out again: the splice takes the kept tree with no walk, and only the layout is
/// charged (1/8 per box).
#[test]
fn a_forced_read_after_an_element_scroll_and_writes_placed_nowhere_lays_out_only() {
    let mut body = format!("<!doctype html><body style=margin:0><div id=m style=width:10px></div>\
        <div id=sc style='height:20px;overflow:auto'><div style=height:200px></div></div>{SHADOW_HOST}");
    for i in 0..300 {
        body.push_str(&format!("<div class=r>{i}</div>"));
    }
    let charged = |script: &str| {
        set_retained_styles_for_test(Some(RetainedStyles::Boxes));
        let mut engine = Engine::new(EngineConfig::default()).expect("engine");
        let view = engine.create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 200 }).expect("view");
        engine.load_html(view, &body).expect("load_html");
        let walked = forced_layout_elements();
        engine.execute_script(view, &format!("var m = document.getElementById('m'), sc = document.getElementById('sc'); {script}")).unwrap();
        let walked = forced_layout_elements().wrapping_sub(walked);
        set_retained_styles_for_test(None);
        walked
    };
    let first = "m.style.width = '20px'; m.offsetWidth;";
    let charged = charged(&format!("{first} sc.scrollTop = 30; m.classList.add('unread'); window.__w = m.offsetWidth;"))
        .wrapping_sub(charged(first));
    assert!(charged > 0 && charged <= 50, "the forced read after a scroll and an unread class write was charged {charged}");
}

/// And lays out nothing: nothing it reads has changed since the last forced layout, so it answers
/// from that layout (charged 0: no element styled, no box laid out).
#[test]
fn a_forced_read_after_writes_the_set_places_nowhere_lays_out_nothing() {
    let (charged, forced, _) = charged_after_first_read("m.classList.add('unread'); m.setAttribute('data-x', '1'); window.__w = m.offsetWidth;");
    assert_eq!(forced, 1, "the read after the unread writes is a forced read");
    assert_eq!(charged, 0, "the forced read after writes no rule reads was charged {charged}");
}

/// What such a read answers is what a full build answers, and a write the set does place after
/// it is laid out (under boxes-verify: no splice differs).
#[test]
fn a_forced_read_after_an_empty_set_answers_as_a_full_build() {
    set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
    let mismatches = splice_mismatches_for_test();
    let verified = answers_verified_for_test();
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine.create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 200 }).expect("view");
    engine
        .load_html(view, &format!("<!doctype html><body style=margin:0><div id=m>m</div><div id=n>n</div><div>after</div>{SHADOW_HOST}"))
        .expect("load_html");
    engine
        .execute_script(view, "var m = document.getElementById('m'), n = document.getElementById('n'); \
            m.style.width = '20px'; var a = m.offsetWidth; m.classList.add('unread'); var b = m.offsetWidth; \
            n.style.height = '30px'; var c = n.nextElementSibling.offsetTop; m.classList.add('also'); \
            window.__w = [a, b, c, n.offsetHeight, m.offsetWidth].join(',');")
        .unwrap();
    let _ = engine.relayout(view);
    let mismatches = splice_mismatches_for_test() - mismatches;
    let verified = answers_verified_for_test() - verified;
    set_retained_styles_for_test(None);
    // A full build's values (m 20 px wide, one 18 px line; n 30 px tall, so the next block at 48).
    assert_eq!(read(&mut engine, view, "window.__w"), "20,20,48,30,20");
    assert_eq!(mismatches, 0);
    // The reads after the unread class writes would have been answered from the last forced
    // layout: boxes-verify laid them out fresh and compared.
    assert!(verified > 0, "no read was checked against a fresh layout");
}

const DROPDOWN_FIXTURE: &str = r#"<!doctype html>
<style>
  body { margin: 0; }
  .dropdown { display: flex; flex-direction: column; position: relative; width: 140px; }
  .toggle { position: absolute; top: 1px; left: 0; width: 100%; height: 30px; margin: 0; }
  .label { position: relative; height: 32px; display: flex; align-items: center; }
  .icon { position: relative; width: 32px; height: 32px; }
  .icon-inner { display: block; position: absolute; top: 0; left: 0; }
  .icon-inner span { position: absolute; display: block; width: 16px; height: 4px; top: 0; left: 0; transition: all 0.3s ease; }
  .icon-inner span:nth-child(1) { transform: translate(2px, 0) rotate(35deg); }
  .icon-inner span:nth-child(2) { transform: translate(14px, 0) rotate(145deg); }
  .toggle:checked ~ .label .icon-inner span:nth-child(1) { transform: translate(2px, 0) rotate(-35deg); }
  .toggle:checked ~ .label .icon-inner span:nth-child(2) { transform: translate(14px, 0) rotate(215deg); }
  .menu { display: none; position: absolute; top: 100%; left: -8px; min-width: 200px; margin: 0; padding: 0 8px; list-style: none; }
  .toggle:checked ~ .menu { display: flex; flex-direction: column; align-items: flex-start; }
  .menu li { height: 24px; }
  .after { height: 50px; }
</style>
<body>
  <div class="dropdown">
    <input id="toggle" class="toggle" type="checkbox">
    <label for="toggle" class="label">
      <span>More</span>
      <div class="icon"><span class="icon-inner"><span></span><span></span></span></div>
    </label>
    <ul id="menu" class="menu"><li>US</li><li>World</li><li>Politics</li></ul>
  </div>
  <div id="after" class="after">After</div>
</body>"#;

#[test]
fn abspos_dropdown_toggle_patches_in_boxes_and_default_modes_and_matches_verify() {
    let script = r#"
        var t = document.getElementById('toggle');
        var m = document.getElementById('menu');
        var a = document.getElementById('after');
        var out = [];
        for (var i = 0; i < 4; i++) {
            t.click();
            var r1 = m.getBoundingClientRect();
            out.push([Math.round(r1.left), Math.round(r1.top), Math.round(r1.width), Math.round(r1.height), a.offsetTop].join(':'));
            t.click();
            var r2 = m.getBoundingClientRect();
            out.push([Math.round(r2.width), Math.round(r2.height), a.offsetTop].join(':'));
        }
        window.__w = out.join('|');
    "#;

    // 1) Verify mode checks every single patched tree against a full layout.
    set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
    let mismatches_before = splice_mismatches_for_test();
    let mut verify_engine = Engine::new(EngineConfig::default()).expect("engine");
    let v_view = verify_engine
        .create_headless_view(Bounds { x: 0, y: 0, width: 600, height: 400 })
        .expect("view");
    verify_engine.load_html(v_view, DROPDOWN_FIXTURE).expect("load_html");
    verify_engine.execute_script(v_view, script).unwrap();
    let _ = verify_engine.relayout(v_view);
    let expected = read(&mut verify_engine, v_view, "window.__w");
    let verify_mismatches = splice_mismatches_for_test() - mismatches_before;
    set_retained_styles_for_test(None);
    assert_eq!(verify_mismatches, 0, "abspos dropdown patch differed from full layout");
    assert!(expected.starts_with("-8:32:216:72:32|0:0:32"), "unexpected geometry: {expected}");

    // 2) Both `Boxes` and `Off` must hit the localized abspos patch and return identical geometry.
    for mode in [RetainedStyles::Boxes, RetainedStyles::Off] {
        set_retained_styles_for_test(Some(mode));
        let mut engine = Engine::new(EngineConfig::default()).expect("engine");
        let view = engine
            .create_headless_view(Bounds { x: 0, y: 0, width: 600, height: 400 })
            .expect("view");
        engine.load_html(view, DROPDOWN_FIXTURE).expect("load_html");
        engine.execute_script(view, script).unwrap();
        let _ = engine.relayout(view);
        let actual = read(&mut engine, view, "window.__w");
        let patches = engine.views.get(&view).unwrap().lay.abspos_patches.get();
        set_retained_styles_for_test(None);
        assert_eq!(actual, expected, "mode {mode:?} geometry diverged");
        assert!(patches >= 8, "mode {mode:?} expected >=8 abspos patches, got {patches}");
    }
}

#[test]
fn inflow_sibling_resize_falls_back_cleanly_under_abspos_patch() {
    let page = r#"<!doctype html>
    <body style="margin:0">
      <div id="a" style="height:20px">A</div>
      <div id="b" style="height:20px">B</div>
    </body>"#;
    set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
    let mismatches_before = splice_mismatches_for_test();
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine
        .create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 300 })
        .expect("view");
    engine.load_html(view, page).expect("load_html");
    engine
        .execute_script(
            view,
            "var a = document.getElementById('a'), b = document.getElementById('b'); \
             var y0 = b.offsetTop; a.style.height = '60px'; var y1 = b.offsetTop; \
             window.__w = y0 + ',' + y1;",
        )
        .unwrap();
    let _ = engine.relayout(view);
    let out = read(&mut engine, view, "window.__w");
    let mismatches = splice_mismatches_for_test() - mismatches_before;
    set_retained_styles_for_test(None);
    assert_eq!(out, "20,60");
    assert_eq!(mismatches, 0);
}

#[test]
fn inline_svg_mutations_defer_svg_parse_during_forced_reads_and_paint_identically() {
    let mut paths = String::new();
    for i in 0..80 {
        paths.push_str(&format!("<path id='p{i}' d='M0 {i} L100 {i}' stroke='black'/>"));
    }
    let page = format!(
        "<!doctype html><body style='margin:0'>\
         <div id='wrap'><svg id='chart' width='400' height='200'>{paths}</svg></div>\
         <div id='after' style='height:20px'>ok</div></body>"
    );
    let script = r#"
        var p = document.getElementById('p0');
        var chart = document.getElementById('chart');
        var wrap = document.getElementById('wrap');
        var out = [];
        for (var i = 0; i < 12; i++) {
            p.setAttribute('d', 'M' + i + ' 0 L100 ' + i);
            var r = chart.getBoundingClientRect();
            var c = getComputedStyle(wrap).display;
            out.push(Math.round(r.width) + 'x' + Math.round(r.height) + ':' + c);
        }
        window.__w = out[0] + '|' + out[11];
    "#;

    // 1) Verify under BoxesVerify + forced_reuse::Verify: zero mismatches.
    set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
    forced_reuse::set_mode_for_test(Some(forced_reuse::Mode::Verify));
    let mismatches_before = splice_mismatches_for_test();
    let forced_diffs_before = forced_reuse::differences();
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine
        .create_headless_view(Bounds { x: 0, y: 0, width: 600, height: 400 })
        .expect("view");
    engine.load_html(view, &page).expect("load_html");
    engine.execute_script(view, script).unwrap();
    let _ = engine.relayout(view);
    let out_v = read(&mut engine, view, "window.__w");
    let mismatches = splice_mismatches_for_test() - mismatches_before;
    let forced_diffs = forced_reuse::differences() - forced_diffs_before;
    forced_reuse::set_mode_for_test(None);
    set_retained_styles_for_test(None);
    assert_eq!(out_v, "400x200:block|400x200:block");
    assert_eq!(mismatches, 0, "deferred inline SVG forced reads mismatched full build");
    assert_eq!(forced_diffs, 0, "deferred inline SVG forced reuse mismatched full build");

    // 2) Under Boxes mode, svg_cache must NOT parse all 12 intermediate SVG mutations during the task.
    set_retained_styles_for_test(Some(RetainedStyles::Boxes));
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine
        .create_headless_view(Bounds { x: 0, y: 0, width: 600, height: 400 })
        .expect("view");
    engine.load_html(view, &page).expect("load_html");
    let cache_before = engine.lctx.svg_cache.borrow().len();
    engine.execute_script(view, script).unwrap();
    let cache_after_script = engine.lctx.svg_cache.borrow().len();
    let actual = read(&mut engine, view, "window.__w");
    set_retained_styles_for_test(None);
    assert_eq!(actual, out_v);
    // `execute_script` flushes once at end of task, so all 12 intermediate forced reads
    // must parse 0 SVGs and the final end-of-task frame parses exactly 1 SVG (total +1, not +12).
    assert_eq!(
        cache_after_script,
        cache_before + 1,
        "forced reads should defer SVG parsing until end-of-task paint (before={cache_before}, after={cache_after_script})"
    );
}

/// Negative control: an `<svg><use href="#sym"/></svg>` with no width/height/viewBox attributes
/// and a `<svg viewBox="0 0 40 20">` without width/height both match full layout under `BoxesVerify`.
#[test]
fn unsized_use_svg_still_measures_from_symbol_viewbox_on_forced_read() {
    let page = r##"<!doctype html><body style="margin:0">
      <svg style="display:none"><symbol id="sym" viewBox="0 0 40 20"><rect width="40" height="20"/></symbol></svg>
      <div style="width:100px"><svg id="vb" viewBox="0 0 40 20"><rect width="40" height="20"/></svg><svg id="icon"><use href="#sym"/></svg></div>
    </body>"##;
    set_retained_styles_for_test(Some(RetainedStyles::BoxesVerify));
    let mismatches_before = splice_mismatches_for_test();
    let mut engine = Engine::new(EngineConfig::default()).expect("engine");
    let view = engine
        .create_headless_view(Bounds { x: 0, y: 0, width: 400, height: 300 })
        .expect("view");
    engine.load_html(view, page).expect("load_html");
    engine
        .execute_script(
            view,
            "var vb = document.getElementById('vb'), icon = document.getElementById('icon'); \
             vb.setAttribute('data-t', '1'); icon.setAttribute('data-t', '1'); \
             var rv = vb.getBoundingClientRect(); var ri = icon.getBoundingClientRect(); \
             window.__w = Math.round(rv.width) + 'x' + Math.round(rv.height) + '|' + Math.round(ri.width) + 'x' + Math.round(ri.height);",
        )
        .unwrap();
    let _ = engine.relayout(view);
    let out = read(&mut engine, view, "window.__w");
    let mismatches = splice_mismatches_for_test() - mismatches_before;
    set_retained_styles_for_test(None);
    assert_eq!(out, "100x50|300x150");
    assert_eq!(mismatches, 0);
}
