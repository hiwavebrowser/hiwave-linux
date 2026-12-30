//! `RegExp.prototype` symbol methods (`[Symbol.match]`, `[Symbol.matchAll]`, `[Symbol.replace]`,
//! `[Symbol.search]`, `[Symbol.split]`), `%RegExpStringIteratorPrototype%`, and the `RegExpCreate`
//! fallback used by `String.prototype.{match, matchAll, search}`.
use super::last;
use super::run::{find_raw, program, programs, record_last, record_last_from_memory, regexp_exec, result as exec_result, Program};
use super::{checked, is_fast_regexp, read_fast_last_index, set_last, set_last_value, write_fast_last_index};
use crate::buffer::species_constructor;
use crate::iterator::{result as iter_result, wrong_receiver};
use crate::message::wrong_value;
use crate::string::text::{fill, lend, length, unit, work, MAX_LENGTH};
use crate::string::{cut, Gathered};
use crate::{element, kept, length_of, Out};
use sg_vm::{names, Args, Attrs, Class, Halt, Key, Local, NativeFn, Scope, Store};
use std::ops::Range;

/// Internal slots of a `RegExpStringIterator`.
const ITER_REGEXP: u8 = 0;
const ITER_STRING: u8 = 1;
const ITER_FLAGS: u8 = 2;

const FLAG_GLOBAL: i32 = 1;
const FLAG_UNICODE: i32 = 2;

pub(super) fn install<S: Store>(cx: &Scope<'_, S>, proto: Local) -> Result<(), Halt> {
    let iter_proto = cx.object_with(cx.at(kept::ITERATOR_PROTO), Class::Ordinary, 0)?;
    cx.keep(kept::REGEXP_ITERATOR_PROTO, iter_proto);
    cx.method(iter_proto, "next", 0, match_all_next::<S>)?;
    cx.define(iter_proto, Key::TO_STRING_TAG, cx.string("RegExp String Iterator")?, Attrs::CONFIGURABLE)?;

    let methods: [(Key, &str, u32, NativeFn<S>); 5] = [
        (Key::MATCH, "[Symbol.match]", 1, match_::<S>),
        (Key::MATCH_ALL, "[Symbol.matchAll]", 1, match_all::<S>),
        (Key::REPLACE, "[Symbol.replace]", 2, replace::<S>),
        (Key::SEARCH, "[Symbol.search]", 1, search::<S>),
        (Key::SPLIT, "[Symbol.split]", 2, split::<S>),
    ];
    for (key, name, arity, f) in methods {
        let each = cx.child();
        let func = each.function(name, arity, f)?;
        each.define(proto, key, func, Attrs::HIDDEN)?;
    }
    Ok(())
}

/// `RegExpCreate(pattern, flags)` followed by `Invoke(rx, key, [text])` for `String.prototype.{match, matchAll, search}`.
pub(crate) fn by_pattern<'s, S: Store>(cx: &'s Scope<'_, S>, text: Local<'s>, pattern: Local<'s>, key: Key, global: bool) -> Out<'s> {
    let flags = if global { cx.string("g")? } else { cx.undefined() };
    let (source, flags) = checked(cx, pattern, flags)?;
    let rx = cx.regexp(cx.at(kept::REGEXP), source, flags.bits())?;
    let method = cx.get(rx, key)?;
    if !cx.is_callable(method) {
        return Err(wrong_value(cx, method, " is not a function"));
    }
    cx.call(method, rx, &[text])
}

fn require_object<S: Store>(cx: &Scope<'_, S>, value: Local, method: &str) -> Result<(), Halt> {
    if cx.is_object(value) {
        Ok(())
    } else {
        Err(wrong_receiver(cx, value, method))
    }
}

fn has_flag<S: Store>(cx: &Scope<'_, S>, flags: Local, letter: u8) -> bool {
    lend(cx, flags, |t| !t.all(|u| u != u16::from(letter)))
}

/// `AdvanceStringIndex(S, index, unicode)`.
fn advance_string_index<S: Store>(cx: &Scope<'_, S>, text: Local, index: u64, unicode: bool) -> u64 {
    if !unicode {
        return index + 1;
    }
    let len = length(cx, text) as u64;
    if index + 1 >= len {
        return index + 1;
    }
    let at = index as usize;
    let first = unit(cx, text, at);
    if (0xD800..=0xDBFF).contains(&first) {
        let second = unit(cx, text, at + 1);
        if (0xDC00..=0xDFFF).contains(&second) {
            return index + 2;
        }
    }
    index + 1
}

// ---- [Symbol.match] ----

fn snapshot_last<S: Store>(cx: &Scope<'_, S>, range: Range<usize>) -> Result<last::Last, Halt> {
    let memory = programs(cx)?.memory.borrow();
    let caps = memory.captures();
    Ok(if caps.len() == 0 {
        last::Last::from_whole(range)
    } else {
        last::Last::new(range, caps)
    })
}

fn snapshot_caps_and_last<S: Store>(
    cx: &Scope<'_, S>,
    range: Range<usize>,
    caps_buf: &mut Vec<Option<Range<usize>>>,
) -> Result<last::Last, Halt> {
    let memory = programs(cx)?.memory.borrow();
    let caps = memory.captures();
    caps_buf.clear();
    if caps.len() == 0 {
        Ok(last::Last::from_whole(range))
    } else {
        caps_buf.extend(caps);
        Ok(last::Last::new(range, caps_buf.iter().cloned()))
    }
}

fn match_<'s, S: Store>(cx: &'s Scope<'_, S>, args: Args<'s>) -> Out<'s> {
    let rx = args.this();
    require_object(cx, rx, "RegExp.prototype.@@match")?;
    let s = cx.to_string(args.get(0))?;
    if is_fast_regexp(cx, rx, false) {
        if let Some((init_last, writable, _)) = read_fast_last_index(cx, rx) {
            let prog = program(cx, rx)?;
            let global = prog.flags.global();
            let sticky = prog.flags.sticky();
            if !(global || sticky) || writable {
                return match_fast(cx, rx, s, &prog, init_last);
            }
        }
    }
    let flags = cx.to_string(cx.get(rx, names::FLAGS)?)?;
    if !has_flag(cx, flags, b'g') {
        return Ok(regexp_exec(cx, rx, s)?.unwrap_or_else(|| cx.null()));
    }
    let full_unicode = has_flag(cx, flags, b'u') || has_flag(cx, flags, b'v');
    set_last(cx, rx, 0)?;
    let array = cx.array()?;
    let mut n: u32 = 0;
    loop {
        let each = cx.child();
        each.charge(1)?;
        let Some(matched) = regexp_exec(&each, rx, s)? else {
            return Ok(if n == 0 { cx.null() } else { array });
        };
        let match_str = each.to_string(each.get(matched, Key::Index(0))?)?;
        each.define(array, Key::Index(n), match_str, Attrs::DATA)?;
        if length(&each, match_str) == 0 {
            let this_index = each.to_length(each.get(rx, names::LAST_INDEX)?)?;
            let next_index = advance_string_index(&each, s, this_index, full_unicode);
            set_last(&each, rx, next_index)?;
        }
        n = n.checked_add(1).ok_or(Halt::Unsupported("too many RegExp matches"))?;
    }
}

fn match_fast<'s, S: Store>(
    cx: &'s Scope<'_, S>,
    rx: Local,
    s: Local<'s>,
    prog: &Program,
    init_last: u64,
) -> Out<'s> {
    let global = prog.flags.global();
    let sticky = prog.flags.sticky();
    let full_unicode = prog.flags.reads_code_points();
    let size = length(cx, s);
    if !global {
        let start = if sticky { usize::try_from(init_last).unwrap_or(usize::MAX) } else { 0 };
        let found = if start > size { None } else { find_raw(cx, prog, s, start, sticky)? };
        let Some(range) = found else {
            if sticky {
                write_fast_last_index(cx, rx, 0);
            }
            return Ok(cx.null());
        };
        if sticky {
            write_fast_last_index(cx, rx, range.end as u64);
        }
        record_last_from_memory(cx, s, range.clone())?;
        cx.charge(work(range.end.saturating_sub(start)))?;
        return exec_result(cx, prog, s, range);
    }
    write_fast_last_index(cx, rx, 0);
    let mut array: Option<Local<'s>> = None;
    let mut n: u32 = 0;
    let mut pos: usize = 0;
    let mut last_match: Option<last::Last> = None;
    let mut last_whole: Option<Range<usize>> = None;
    let has_groups = prog.groups > 0;
    while pos <= size {
        let Some(range) = find_raw(cx, prog, s, pos, sticky)? else {
            break;
        };
        if has_groups {
            last_match = Some(snapshot_last(cx, range.clone())?);
        } else {
            last_whole = Some(range.clone());
        }
        let arr = match array {
            Some(a) => a,
            None => {
                let a = cx.array()?;
                array = Some(a);
                a
            }
        };
        let each = cx.child();
        each.charge(1 + work(range.end.saturating_sub(pos)))?;
        each.define(arr, Key::Index(n), cut(&each, s, range.start, range.end)?, Attrs::DATA)?;
        n = n.checked_add(1).ok_or(Halt::Unsupported("too many RegExp matches"))?;
        pos = if range.start == range.end {
            advance_string_index(&each, s, range.end as u64, full_unicode) as usize
        } else {
            range.end
        };
    }
    if let Some(lm) = last_match {
        record_last(cx, s, lm)?;
    } else if let Some(whole) = last_whole {
        record_last(cx, s, last::Last::from_whole(whole))?;
    }
    Ok(array.unwrap_or_else(|| cx.null()))
}

// ---- [Symbol.matchAll] and %RegExpStringIteratorPrototype% ----

fn match_all<'s, S: Store>(cx: &'s Scope<'_, S>, args: Args<'s>) -> Out<'s> {
    let r = args.this();
    require_object(cx, r, "RegExp.prototype.@@matchAll")?;
    let s = cx.to_string(args.get(0))?;
    let ctor = species_constructor(cx, r)?.unwrap_or_else(|| cx.at(kept::REGEXP_CONSTRUCTOR));
    let flags = cx.to_string(cx.get(r, names::FLAGS)?)?;
    let matcher = cx.construct(ctor, &[r, flags])?;
    let last_index = cx.to_length(cx.get(r, names::LAST_INDEX)?)?;
    set_last(cx, matcher, last_index)?;
    let global = has_flag(cx, flags, b'g');
    let full_unicode = has_flag(cx, flags, b'u') || has_flag(cx, flags, b'v');
    let bits = if global { FLAG_GLOBAL } else { 0 } | if full_unicode { FLAG_UNICODE } else { 0 };
    let iter = cx.object_with(cx.at(kept::REGEXP_ITERATOR_PROTO), Class::RegExpStringIterator, 3)?;
    cx.set_slot(iter, ITER_REGEXP, matcher);
    cx.set_slot(iter, ITER_STRING, s);
    cx.set_slot(iter, ITER_FLAGS, cx.int(bits));
    Ok(iter)
}

fn match_all_next<'s, S: Store>(cx: &'s Scope<'_, S>, args: Args<'s>) -> Out<'s> {
    let this = args.this();
    if !cx.is_object(this) || cx.class(this) != Class::RegExpStringIterator {
        return Err(wrong_receiver(cx, this, "%RegExpStringIterator%.prototype.next"));
    }
    let rx = cx.slot(this, ITER_REGEXP)?;
    if cx.is_undefined(rx) {
        return iter_result(cx, cx.undefined(), true);
    }
    let s = cx.slot(this, ITER_STRING)?;
    let bits = cx.to_int32(cx.slot(this, ITER_FLAGS)?)?;
    let Some(matched) = regexp_exec(cx, rx, s)? else {
        cx.set_slot(this, ITER_REGEXP, cx.undefined());
        cx.set_slot(this, ITER_STRING, cx.undefined());
        return iter_result(cx, cx.undefined(), true);
    };
    if (bits & FLAG_GLOBAL) == 0 {
        cx.set_slot(this, ITER_REGEXP, cx.undefined());
        cx.set_slot(this, ITER_STRING, cx.undefined());
        return iter_result(cx, matched, false);
    }
    let match_str = cx.to_string(cx.get(matched, Key::Index(0))?)?;
    if length(cx, match_str) == 0 {
        let this_index = cx.to_length(cx.get(rx, names::LAST_INDEX)?)?;
        let next_index = advance_string_index(cx, s, this_index, (bits & FLAG_UNICODE) != 0);
        set_last(cx, rx, next_index)?;
    }
    iter_result(cx, matched, false)
}

// ---- [Symbol.replace] ----

fn replace<'s, S: Store>(cx: &'s Scope<'_, S>, args: Args<'s>) -> Out<'s> {
    let rx = args.this();
    require_object(cx, rx, "RegExp.prototype.@@replace")?;
    let s = cx.to_string(args.get(0))?;
    let len_s = length(cx, s);
    let replace_value = args.get(1);
    let functional = cx.is_callable(replace_value);
    let replace_str = if functional { replace_value } else { cx.to_string(replace_value)? };
    if is_fast_regexp(cx, rx, false) {
        if let Some((init_last, writable, _)) = read_fast_last_index(cx, rx) {
            let prog = program(cx, rx)?;
            let global = prog.flags.global();
            let sticky = prog.flags.sticky();
            if !(global || sticky) || writable {
                return replace_fast(cx, rx, s, len_s, replace_value, functional, replace_str, &prog, init_last);
            }
        }
    }
    let flags = cx.to_string(cx.get(rx, names::FLAGS)?)?;
    let global = has_flag(cx, flags, b'g');
    let full_unicode = global && (has_flag(cx, flags, b'u') || has_flag(cx, flags, b'v'));
    if global {
        set_last(cx, rx, 0)?;
    }

    let results = cx.array()?;
    let mut results_len: u32 = 0;
    loop {
        let each = cx.child();
        each.charge(1)?;
        let Some(matched) = regexp_exec(&each, rx, s)? else {
            break;
        };
        each.define(results, Key::Index(results_len), matched, Attrs::DATA)?;
        results_len = results_len.checked_add(1).ok_or(Halt::Unsupported("too many RegExp matches"))?;
        if !global {
            break;
        }
        let match_str = each.to_string(each.get(matched, Key::Index(0))?)?;
        if length(&each, match_str) == 0 {
            let this_index = each.to_length(each.get(rx, names::LAST_INDEX)?)?;
            let next_index = advance_string_index(&each, s, this_index, full_unicode);
            set_last(&each, rx, next_index)?;
        }
    }

    let mut accumulated = Some(Gathered::new(cx)?);
    let mut total_len: usize = 0;
    let mut overflow = false;
    let mut next_source_pos: usize = 0;
    for i in 0..results_len {
        let each = cx.child();
        each.charge(1)?;
        let result = each.get(results, Key::Index(i))?;
        let n_captures = length_of(&each, result)?.saturating_sub(1);
        let matched = each.to_string(each.get(result, Key::Index(0))?)?;
        let match_len = length(&each, matched);
        let position = each.to_integer(each.get(result, names::INDEX)?)?.clamp(0.0, len_s as f64) as usize;

        if functional && n_captures > 65_530 {
            return Err(Halt::Unsupported("more arguments than a call can take"));
        }
        let captures = each.array()?;
        let mut cap_count: u32 = 0;
        for n in 1..=n_captures {
            let sub = each.child();
            sub.charge(1)?;
            let mut cap = sub.get(result, element(&sub, n)?)?;
            if !sub.is_undefined(cap) {
                cap = sub.to_string(cap)?;
            }
            sub.define(captures, Key::Index(cap_count), cap, Attrs::DATA)?;
            cap_count = cap_count.checked_add(1).ok_or(Halt::Unsupported("too many RegExp captures"))?;
        }

        let mut named_captures = each.get(result, names::GROUPS)?;
        let keep = position >= next_source_pos;
        if functional {
            let mut call_args = Vec::with_capacity(cap_count as usize + 4);
            call_args.push(matched);
            for c in 0..cap_count {
                call_args.push(each.get(captures, Key::Index(c))?);
            }
            call_args.push(each.number(position as f64));
            call_args.push(s);
            if !each.is_undefined(named_captures) {
                call_args.push(named_captures);
            }
            let replacement = each.to_string(each.call(replace_value, each.undefined(), &call_args)?)?;
            if keep {
                if !overflow {
                    let prefix_len = position - next_source_pos;
                    let rep_len = length(&each, replacement);
                    match total_len.checked_add(prefix_len).and_then(|n| n.checked_add(rep_len)) {
                        Some(n) if n <= MAX_LENGTH => {
                            total_len = n;
                            if let Some(acc) = accumulated.as_mut() {
                                acc.push(&each, cut(&each, s, next_source_pos, position)?)?;
                                acc.push(&each, replacement)?;
                            }
                        }
                        _ => {
                            overflow = true;
                            accumulated = None;
                        }
                    }
                }
                next_source_pos = position.saturating_add(match_len);
            }
        } else {
            if !each.is_undefined(named_captures) {
                named_captures = each.to_object(named_captures)?;
            }
            if keep && !overflow {
                let prefix_len = position - next_source_pos;
                match total_len.checked_add(prefix_len) {
                    Some(n) if n <= MAX_LENGTH => {
                        total_len = n;
                        if let Some(acc) = accumulated.as_mut() {
                            acc.push(&each, cut(&each, s, next_source_pos, position)?)?;
                        }
                    }
                    _ => {
                        overflow = true;
                        accumulated = None;
                    }
                }
            }
            push_substitution(
                &each,
                matched,
                s,
                position,
                captures,
                cap_count,
                named_captures,
                replace_str,
                keep,
                &mut accumulated,
                &mut total_len,
                &mut overflow,
            )?;
            if keep {
                next_source_pos = position.saturating_add(match_len);
            }
        }
    }
    if overflow {
        return Err(cx.range_error("Invalid string length"));
    }
    let mut accumulated = accumulated.expect("accumulated present when not overflowed");
    if next_source_pos < len_s {
        let tail_len = len_s - next_source_pos;
        if total_len.checked_add(tail_len).is_none_or(|n| n > MAX_LENGTH) {
            return Err(cx.range_error("Invalid string length"));
        }
        let tail = cx.child();
        accumulated.push(&tail, cut(&tail, s, next_source_pos, len_s)?)?;
    }
    accumulated.finish(cx)
}

fn push_piece<S: Store>(
    scope: &Scope<'_, S>,
    piece: Local,
    keep: bool,
    accumulated: &mut Option<Gathered>,
    total_len: &mut usize,
    overflow: &mut bool,
) -> Result<(), Halt> {
    if !keep || *overflow {
        return Ok(());
    }
    let piece_len = length(scope, piece);
    match total_len.checked_add(piece_len) {
        Some(n) if n <= MAX_LENGTH => {
            *total_len = n;
            if let Some(acc) = accumulated.as_mut() {
                acc.push(scope, piece)?;
            }
        }
        _ => {
            *overflow = true;
            *accumulated = None;
        }
    }
    Ok(())
}

/// Streams `GetSubstitution` pieces directly into `accumulated` without building intermediate copies.
/// When `keep` is false or `overflow` becomes true, side effects (named-capture getters and `ToString`)
/// still run while output pieces are discarded.
#[allow(clippy::too_many_arguments)]
fn push_substitution<S: Store>(
    cx: &Scope<'_, S>,
    matched: Local,
    text: Local,
    position: usize,
    captures: Local,
    cap_count: u32,
    named_captures: Local,
    template: Local,
    keep: bool,
    accumulated: &mut Option<Gathered>,
    total_len: &mut usize,
    overflow: &mut bool,
) -> Result<(), Halt> {
    let units = cx.units(template);
    cx.charge(work(units.len()))?;
    if !units.contains(&u16::from(b'$')) {
        return push_piece(cx, template, keep, accumulated, total_len, overflow);
    }
    let len = units.len();
    let text_len = length(cx, text);
    let tail_pos = position.saturating_add(length(cx, matched));
    let mut written = 0;
    let mut i = 0;

    while i < len {
        let Some(rel) = units[i..].iter().position(|&u| u == u16::from(b'$')) else {
            break;
        };
        let at = i + rel;
        if at + 1 >= len {
            break;
        }
        let each = cx.child();
        each.charge(1)?;
        let next = units[at + 1];
        match u8::try_from(next) {
            Ok(b'$') => {
                if keep && !*overflow {
                    push_piece(&each, cut(&each, template, written, at)?, keep, accumulated, total_len, overflow)?;
                    push_piece(&each, each.string("$")?, keep, accumulated, total_len, overflow)?;
                }
                written = at + 2;
                i = written;
            }
            Ok(b'&') => {
                if keep && !*overflow {
                    push_piece(&each, cut(&each, template, written, at)?, keep, accumulated, total_len, overflow)?;
                    push_piece(&each, matched, keep, accumulated, total_len, overflow)?;
                }
                written = at + 2;
                i = written;
            }
            Ok(b'`') => {
                if keep && !*overflow {
                    push_piece(&each, cut(&each, template, written, at)?, keep, accumulated, total_len, overflow)?;
                    push_piece(&each, cut(&each, text, 0, position)?, keep, accumulated, total_len, overflow)?;
                }
                written = at + 2;
                i = written;
            }
            Ok(b'\'') => {
                if keep && !*overflow {
                    push_piece(&each, cut(&each, template, written, at)?, keep, accumulated, total_len, overflow)?;
                    if tail_pos < text_len {
                        push_piece(&each, cut(&each, text, tail_pos, text_len)?, keep, accumulated, total_len, overflow)?;
                    }
                }
                written = at + 2;
                i = written;
            }
            Ok(d @ b'0'..=b'9') => {
                let d1 = u32::from(d - b'0');
                let second = units.get(at + 2).copied().and_then(|u| u8::try_from(u).ok()).filter(u8::is_ascii_digit);
                let chosen = match second {
                    Some(d2) if (1..=cap_count).contains(&(d1 * 10 + u32::from(d2 - b'0'))) => Some((d1 * 10 + u32::from(d2 - b'0'), 3)),
                    _ if (1..=cap_count).contains(&d1) => Some((d1, 2)),
                    _ => None,
                };
                if let Some((index, advance)) = chosen {
                    let cap = each.get(captures, Key::Index(index - 1))?;
                    if keep && !*overflow {
                        push_piece(&each, cut(&each, template, written, at)?, keep, accumulated, total_len, overflow)?;
                        if !each.is_undefined(cap) {
                            push_piece(&each, cap, keep, accumulated, total_len, overflow)?;
                        }
                    }
                    written = at + advance;
                    i = written;
                } else {
                    i = at + 1;
                }
            }
            Ok(b'<') if !each.is_undefined(named_captures) => {
                if let Some(rel_gt) = units[at + 2..].iter().position(|&u| u == u16::from(b'>')) {
                    let gt = at + 2 + rel_gt;
                    let name = each.string_units(&units[at + 2..gt])?;
                    let key = each.to_key(name)?;
                    let capture = each.get(named_captures, key)?;
                    let capture_str = if each.is_undefined(capture) { None } else { Some(each.to_string(capture)?) };
                    if keep && !*overflow {
                        push_piece(&each, cut(&each, template, written, at)?, keep, accumulated, total_len, overflow)?;
                        if let Some(s) = capture_str {
                            push_piece(&each, s, keep, accumulated, total_len, overflow)?;
                        }
                    }
                    written = gt + 1;
                    i = written;
                } else {
                    i = at + 2;
                }
            }
            _ => i = at + 1,
        }
    }
    if written < len && keep && !*overflow {
        let tail = cx.child();
        push_piece(&tail, cut(&tail, template, written, len)?, keep, accumulated, total_len, overflow)?;
    }
    Ok(())
}

enum ReplaceSpan {
    Source(Range<usize>),
    Template(Range<usize>),
    Dollar,
}

enum FnReplaceSpan {
    Source(Range<usize>),
    Repl(u32),
}

#[inline]
fn push_replace_span(
    spans: &mut Vec<ReplaceSpan>,
    span: ReplaceSpan,
    span_len: usize,
    total_len: &mut usize,
    overflow: &mut bool,
) {
    if span_len == 0 || *overflow {
        return;
    }
    match total_len.checked_add(span_len) {
        Some(n) if n <= MAX_LENGTH => {
            *total_len = n;
            spans.push(span);
        }
        _ => {
            *overflow = true;
            spans.clear();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn replace_fast<'s, S: Store>(
    cx: &'s Scope<'_, S>,
    rx: Local,
    s: Local<'s>,
    len_s: usize,
    replace_value: Local<'s>,
    functional: bool,
    replace_str: Local<'s>,
    prog: &Program,
    init_last: u64,
) -> Out<'s> {
    let global = prog.flags.global();
    let sticky = prog.flags.sticky();
    let full_unicode = prog.flags.reads_code_points();
    let has_groups = prog.groups > 0;
    let mut pos: usize = if global {
        0
    } else if sticky {
        usize::try_from(init_last).unwrap_or(usize::MAX)
    } else {
        0
    };

    if !functional {
        let rep_len = length(cx, replace_str);
        let has_dollar = rep_len > 0 && lend(cx, replace_str, |t| !t.all(|u| u != u16::from(b'$')));
        let template_units = if has_dollar {
            let u = cx.units(replace_str);
            cx.charge(work(u.len()))?;
            u
        } else {
            Vec::new()
        };
        let mut spans: Vec<ReplaceSpan> = Vec::new();
        let mut total_len: usize = 0;
        let mut overflow = false;
        let mut next_source_pos: usize = 0;
        let mut last_match: Option<last::Last> = None;
        let mut last_whole: Option<Range<usize>> = None;
        let mut final_last_index: u64 = 0;
        let mut matched_any = false;
        let mut caps_buf: Vec<Option<Range<usize>>> = Vec::new();

        while pos <= len_s {
            let Some(range) = find_raw(cx, prog, s, pos, sticky)? else {
                break;
            };
            matched_any = true;
            if has_dollar && has_groups {
                last_match = Some(snapshot_caps_and_last(cx, range.clone(), &mut caps_buf)?);
            } else if has_groups {
                last_match = Some(snapshot_last(cx, range.clone())?);
            } else {
                last_whole = Some(range.clone());
            }
            cx.charge(1 + work(range.end.saturating_sub(pos)))?;
            if range.start > next_source_pos {
                let prefix_len = range.start - next_source_pos;
                push_replace_span(&mut spans, ReplaceSpan::Source(next_source_pos..range.start), prefix_len, &mut total_len, &mut overflow);
            }
            if !has_dollar {
                push_replace_span(&mut spans, ReplaceSpan::Template(0..rep_len), rep_len, &mut total_len, &mut overflow);
            } else {
                collect_substitution_spans(
                    len_s,
                    &range,
                    &caps_buf,
                    &prog.names,
                    &template_units,
                    &mut spans,
                    &mut total_len,
                    &mut overflow,
                );
            }
            next_source_pos = range.end;
            if !global {
                if sticky {
                    final_last_index = range.end as u64;
                }
                break;
            }
            pos = if range.start == range.end {
                advance_string_index(cx, s, range.end as u64, full_unicode) as usize
            } else {
                range.end
            };
        }

        if global {
            write_fast_last_index(cx, rx, 0);
        } else if sticky {
            write_fast_last_index(cx, rx, final_last_index);
        }
        if let Some(lm) = last_match {
            record_last(cx, s, lm)?;
        } else if let Some(whole) = last_whole {
            record_last(cx, s, last::Last::from_whole(whole))?;
        }
        if !matched_any {
            return Ok(s);
        }
        if next_source_pos < len_s {
            let tail_len = len_s - next_source_pos;
            push_replace_span(&mut spans, ReplaceSpan::Source(next_source_pos..len_s), tail_len, &mut total_len, &mut overflow);
        }
        if overflow {
            return Err(cx.range_error("Invalid string length"));
        }
        return fill(cx, total_len, true, |out| {
            for span in spans {
                match span {
                    ReplaceSpan::Source(r) => lend(cx, s, |t| out.put(t.cut(r.start, r.end))),
                    ReplaceSpan::Template(r) => lend(cx, replace_str, |t| out.put(t.cut(r.start, r.end))),
                    ReplaceSpan::Dollar => out.push(u16::from(b'$')),
                }
            }
            Ok(())
        });
    }

    // Functional replacement: collect all matches first (zero JS match/captures array allocations),
    // update `lastIndex` and legacy `RegExp.$1..$9` to match spec ordering, then invoke callback.
    let mut matches: Vec<(Range<usize>, Vec<Option<Range<usize>>>)> = Vec::new();
    let mut last_match: Option<last::Last> = None;
    let mut last_whole: Option<Range<usize>> = None;
    let mut final_last_index: u64 = 0;

    while pos <= len_s {
        let Some(range) = find_raw(cx, prog, s, pos, sticky)? else {
            break;
        };
        let mut caps = Vec::new();
        if has_groups {
            last_match = Some(snapshot_caps_and_last(cx, range.clone(), &mut caps)?);
        } else {
            last_whole = Some(range.clone());
        }
        let m_start = range.start;
        let m_end = range.end;
        cx.charge(1 + work(m_end.saturating_sub(pos)))?;
        matches.push((range, caps));
        if !global {
            if sticky {
                final_last_index = m_end as u64;
            }
            break;
        }
        pos = if m_start == m_end {
            advance_string_index(cx, s, m_end as u64, full_unicode) as usize
        } else {
            m_end
        };
    }

    if global {
        write_fast_last_index(cx, rx, 0);
    } else if sticky {
        write_fast_last_index(cx, rx, final_last_index);
    }
    if let Some(lm) = last_match {
        record_last(cx, s, lm)?;
    } else if let Some(whole) = last_whole {
        record_last(cx, s, last::Last::from_whole(whole))?;
    }
    if matches.is_empty() {
        return Ok(s);
    }

    let repls = cx.array()?;
    let mut repl_count: u32 = 0;
    let mut spans: Vec<FnReplaceSpan> = Vec::with_capacity(matches.len() * 2 + 1);
    let mut total_len: usize = 0;
    let mut overflow = false;
    let mut next_source_pos: usize = 0;
    let has_named = !prog.names.is_empty();

    for (range, caps) in matches {
        let each = cx.child();
        each.charge(1)?;
        if caps.len() > 65_530 {
            return Err(Halt::Unsupported("more arguments than a call can take"));
        }
        let mut call_args = Vec::with_capacity(caps.len() + if has_named { 4 } else { 3 });
        call_args.push(cut(&each, s, range.start, range.end)?);
        for cap in &caps {
            match cap {
                Some(r) => call_args.push(cut(&each, s, r.start, r.end)?),
                None => call_args.push(each.undefined()),
            }
        }
        call_args.push(each.number(range.start as f64));
        call_args.push(s);
        if has_named {
            let groups = each.object_with(each.null(), Class::Ordinary, 0)?;
            for (name, group) in &prog.names {
                let sub = each.child();
                sub.charge(1)?;
                let key = sub.key(name)?;
                let cap_val = caps
                    .get((*group as usize).saturating_sub(1))
                    .and_then(|o| o.as_ref());
                match cap_val {
                    Some(r) => sub.define(groups, key, cut(&sub, s, r.start, r.end)?, Attrs::DATA)?,
                    None if !sub.has_own(groups, key)? => {
                        sub.define(groups, key, sub.undefined(), Attrs::DATA)?;
                    }
                    None => {}
                }
            }
            call_args.push(groups);
        }
        let replacement = each.to_string(each.call(replace_value, each.undefined(), &call_args)?)?;
        if !overflow {
            let prefix_len = range.start - next_source_pos;
            let rep_len = length(&each, replacement);
            match total_len.checked_add(prefix_len).and_then(|n| n.checked_add(rep_len)) {
                Some(n) if n <= MAX_LENGTH => {
                    total_len = n;
                    if prefix_len > 0 {
                        spans.push(FnReplaceSpan::Source(next_source_pos..range.start));
                    }
                    if rep_len > 0 {
                        each.define(repls, Key::Index(repl_count), replacement, Attrs::DATA)?;
                        spans.push(FnReplaceSpan::Repl(repl_count));
                        repl_count += 1;
                    }
                }
                _ => {
                    overflow = true;
                    spans.clear();
                }
            }
        }
        next_source_pos = range.end;
    }

    if !overflow && next_source_pos < len_s {
        let tail_len = len_s - next_source_pos;
        match total_len.checked_add(tail_len) {
            Some(n) if n <= MAX_LENGTH => {
                total_len = n;
                spans.push(FnReplaceSpan::Source(next_source_pos..len_s));
            }
            _ => {
                overflow = true;
                spans.clear();
            }
        }
    }
    if overflow {
        return Err(cx.range_error("Invalid string length"));
    }
    fill(cx, total_len, true, |out| {
        for span in spans {
            match span {
                FnReplaceSpan::Source(r) => lend(cx, s, |t| out.put(t.cut(r.start, r.end))),
                FnReplaceSpan::Repl(idx) => {
                    let each = cx.child();
                    let text = each.get(repls, Key::Index(idx))?;
                    lend(&each, text, |t| out.put(t));
                }
            }
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_substitution_spans(
    text_len: usize,
    matched_range: &Range<usize>,
    caps: &[Option<Range<usize>>],
    named_groups: &[(String, u32)],
    units: &[u16],
    spans: &mut Vec<ReplaceSpan>,
    total_len: &mut usize,
    overflow: &mut bool,
) {
    let len = units.len();
    let cap_count = caps.len() as u32;
    let position = matched_range.start;
    let tail_pos = matched_range.end;
    let mut written = 0;
    let mut i = 0;

    while i < len && !*overflow {
        let Some(rel) = units[i..].iter().position(|&u| u == u16::from(b'$')) else {
            break;
        };
        let at = i + rel;
        if at + 1 >= len {
            break;
        }
        let next = units[at + 1];
        match u8::try_from(next) {
            Ok(b'$') => {
                push_replace_span(spans, ReplaceSpan::Template(written..at), at - written, total_len, overflow);
                push_replace_span(spans, ReplaceSpan::Dollar, 1, total_len, overflow);
                written = at + 2;
                i = written;
            }
            Ok(b'&') => {
                push_replace_span(spans, ReplaceSpan::Template(written..at), at - written, total_len, overflow);
                push_replace_span(
                    spans,
                    ReplaceSpan::Source(matched_range.clone()),
                    matched_range.end - matched_range.start,
                    total_len,
                    overflow,
                );
                written = at + 2;
                i = written;
            }
            Ok(b'`') => {
                push_replace_span(spans, ReplaceSpan::Template(written..at), at - written, total_len, overflow);
                push_replace_span(spans, ReplaceSpan::Source(0..position), position, total_len, overflow);
                written = at + 2;
                i = written;
            }
            Ok(b'\'') => {
                push_replace_span(spans, ReplaceSpan::Template(written..at), at - written, total_len, overflow);
                if tail_pos < text_len {
                    push_replace_span(spans, ReplaceSpan::Source(tail_pos..text_len), text_len - tail_pos, total_len, overflow);
                }
                written = at + 2;
                i = written;
            }
            Ok(d @ b'0'..=b'9') => {
                let d1 = u32::from(d - b'0');
                let second = units.get(at + 2).copied().and_then(|u| u8::try_from(u).ok()).filter(u8::is_ascii_digit);
                let chosen = match second {
                    Some(d2) if (1..=cap_count).contains(&(d1 * 10 + u32::from(d2 - b'0'))) => {
                        Some((d1 * 10 + u32::from(d2 - b'0'), 3))
                    }
                    _ if (1..=cap_count).contains(&d1) => Some((d1, 2)),
                    _ => None,
                };
                if let Some((index, advance)) = chosen {
                    push_replace_span(spans, ReplaceSpan::Template(written..at), at - written, total_len, overflow);
                    if let Some(Some(r)) = caps.get((index - 1) as usize) {
                        push_replace_span(spans, ReplaceSpan::Source(r.clone()), r.end - r.start, total_len, overflow);
                    }
                    written = at + advance;
                    i = written;
                } else {
                    i = at + 1;
                }
            }
            Ok(b'<') if !named_groups.is_empty() => {
                if let Some(rel_gt) = units[at + 2..].iter().position(|&u| u == u16::from(b'>')) {
                    let gt = at + 2 + rel_gt;
                    push_replace_span(spans, ReplaceSpan::Template(written..at), at - written, total_len, overflow);
                    let name = String::from_utf16_lossy(&units[at + 2..gt]);
                    let matched_cap = named_groups.iter().find_map(|(gname, group)| {
                        if *gname == name {
                            caps.get((*group as usize).saturating_sub(1)).and_then(|o| o.as_ref())
                        } else {
                            None
                        }
                    });
                    if let Some(r) = matched_cap {
                        push_replace_span(spans, ReplaceSpan::Source(r.clone()), r.end - r.start, total_len, overflow);
                    }
                    written = gt + 1;
                    i = written;
                } else {
                    i = at + 2;
                }
            }
            _ => i = at + 1,
        }
    }
    if written < len && !*overflow {
        push_replace_span(spans, ReplaceSpan::Template(written..len), len - written, total_len, overflow);
    }
}

// ---- [Symbol.search] ----

fn search<'s, S: Store>(cx: &'s Scope<'_, S>, args: Args<'s>) -> Out<'s> {
    let rx = args.this();
    require_object(cx, rx, "RegExp.prototype.@@search")?;
    let s = cx.to_string(args.get(0))?;
    if is_fast_regexp(cx, rx, false) {
        if let Some((_, writable, is_exact_pos_zero)) = read_fast_last_index(cx, rx) {
            if writable || is_exact_pos_zero {
                let prog = program(cx, rx)?;
                let found = find_raw(cx, &prog, s, 0, prog.flags.sticky())?;
                return match found {
                    Some(range) => {
                        let start = range.start;
                        record_last_from_memory(cx, s, range)?;
                        Ok(cx.number(start as f64))
                    }
                    None => Ok(cx.int(-1)),
                };
            }
        }
    }
    let prev_last = cx.get(rx, names::LAST_INDEX)?;
    if !cx.same_value(prev_last, cx.int(0))? {
        set_last_value(cx, rx, cx.int(0))?;
    }
    let result = regexp_exec(cx, rx, s)?;
    let curr_last = cx.get(rx, names::LAST_INDEX)?;
    if !cx.same_value(curr_last, prev_last)? {
        set_last_value(cx, rx, prev_last)?;
    }
    let Some(result) = result else {
        return Ok(cx.int(-1));
    };
    cx.get(result, names::INDEX)
}

// ---- [Symbol.split] ----

fn split<'s, S: Store>(cx: &'s Scope<'_, S>, args: Args<'s>) -> Out<'s> {
    let rx = args.this();
    require_object(cx, rx, "RegExp.prototype.@@split")?;
    let s = cx.to_string(args.get(0))?;
    let limit_arg = args.get(1);
    if is_fast_regexp(cx, rx, true) && !cx.is_object(limit_arg) {
        let prog = program(cx, rx)?;
        let lim = if cx.is_undefined(limit_arg) { u32::MAX } else { cx.to_uint32(limit_arg)? };
        return split_fast(cx, s, &prog, lim);
    }
    let ctor = species_constructor(cx, rx)?.unwrap_or_else(|| cx.at(kept::REGEXP_CONSTRUCTOR));
    let flags = cx.to_string(cx.get(rx, names::FLAGS)?)?;
    let unicode_matching = has_flag(cx, flags, b'u') || has_flag(cx, flags, b'v');
    let new_flags = if has_flag(cx, flags, b'y') {
        flags
    } else {
        let mut units = cx.units(flags);
        cx.charge(work(units.len()))?;
        if units.len() >= MAX_LENGTH {
            return Err(cx.range_error("Invalid string length"));
        }
        units.push(u16::from(b'y'));
        cx.string_units(&units)?
    };
    let splitter = cx.construct(ctor, &[rx, new_flags])?;
    let array = cx.array()?;
    let mut length_a: u32 = 0;
    let lim = if cx.is_undefined(args.get(1)) { u32::MAX } else { cx.to_uint32(args.get(1))? };
    if lim == 0 {
        return Ok(array);
    }
    let size = length(cx, s);
    if size == 0 {
        if regexp_exec(cx, splitter, s)?.is_some() {
            return Ok(array);
        }
        cx.define(array, Key::Index(0), s, Attrs::DATA)?;
        return Ok(array);
    }
    let mut p: usize = 0;
    let mut q: usize = 0;
    while q < size {
        let each = cx.child();
        each.charge(1)?;
        set_last(&each, splitter, q as u64)?;
        let Some(z) = regexp_exec(&each, splitter, s)? else {
            q = advance_string_index(&each, s, q as u64, unicode_matching) as usize;
            continue;
        };
        let e = each.to_length(each.get(splitter, names::LAST_INDEX)?)?.min(size as u64) as usize;
        if e == p {
            q = advance_string_index(&each, s, q as u64, unicode_matching) as usize;
            continue;
        }
        each.define(array, Key::Index(length_a), cut(&each, s, p, q)?, Attrs::DATA)?;
        length_a += 1;
        if length_a == lim {
            return Ok(array);
        }
        p = e;
        let num_caps = length_of(&each, z)?.saturating_sub(1);
        for i in 1..=num_caps {
            let sub = each.child();
            sub.charge(1)?;
            let next_capture = sub.get(z, element(&sub, i)?)?;
            sub.define(array, Key::Index(length_a), next_capture, Attrs::DATA)?;
            length_a += 1;
            if length_a == lim {
                return Ok(array);
            }
        }
        q = p;
    }
    cx.define(array, Key::Index(length_a), cut(cx, s, p, size)?, Attrs::DATA)?;
    Ok(array)
}

/// Fast path for `RegExp.prototype[Symbol.split]` on an unmodified built-in `RegExp`:
/// scans directly to each match with a non-sticky matcher instead of executing sticky
/// `set_last` + `RegExpExec` + match-array allocation at every character index `q`.
fn split_fast<'s, S: Store>(cx: &'s Scope<'_, S>, s: Local<'s>, prog: &Program, lim: u32) -> Out<'s> {
    let array = cx.array()?;
    if lim == 0 {
        return Ok(array);
    }
    let size = length(cx, s);
    if size == 0 {
        if let Some(range) = find_raw(cx, prog, s, 0, false)? {
            record_last_from_memory(cx, s, range)?;
            return Ok(array);
        }
        cx.define(array, Key::Index(0), s, Attrs::DATA)?;
        return Ok(array);
    }
    let unicode_matching = prog.flags.reads_code_points();
    let has_groups = prog.groups > 0;
    let mut p: usize = 0;
    let mut q: usize = 0;
    let mut length_a: u32 = 0;
    let mut last_match: Option<last::Last> = None;
    let mut last_whole: Option<Range<usize>> = None;
    let mut caps_buf: Vec<Option<Range<usize>>> = Vec::new();

    while q < size {
        let Some(range) = find_raw(cx, prog, s, q, false)? else {
            break;
        };
        // The spec loop condition is `while q < size`: a match starting at `size` is never tested.
        if range.start >= size {
            break;
        }
        let m_start = range.start;
        let m_end = range.end.min(size);
        if has_groups {
            last_match = Some(snapshot_caps_and_last(cx, range, &mut caps_buf)?);
        } else {
            last_whole = Some(range);
        }
        if m_end == p {
            q = advance_string_index(cx, s, m_start as u64, unicode_matching) as usize;
            cx.charge(1)?;
            continue;
        }
        let each = cx.child();
        each.charge(1 + work(m_end.saturating_sub(q)))?;
        each.define(array, Key::Index(length_a), cut(&each, s, p, m_start)?, Attrs::DATA)?;
        length_a += 1;
        if length_a == lim {
            if let Some(lm) = last_match {
                record_last(cx, s, lm)?;
            } else if let Some(whole) = last_whole {
                record_last(cx, s, last::Last::from_whole(whole))?;
            }
            return Ok(array);
        }
        p = m_end;
        for cap in &caps_buf {
            let sub = each.child();
            sub.charge(1)?;
            let val = match cap {
                Some(r) => cut(&sub, s, r.start, r.end)?,
                None => sub.undefined(),
            };
            sub.define(array, Key::Index(length_a), val, Attrs::DATA)?;
            length_a += 1;
            if length_a == lim {
                if let Some(lm) = last_match {
                    record_last(cx, s, lm)?;
                } else if let Some(whole) = last_whole {
                    record_last(cx, s, last::Last::from_whole(whole))?;
                }
                return Ok(array);
            }
        }
        q = p;
    }

    cx.define(array, Key::Index(length_a), cut(cx, s, p, size)?, Attrs::DATA)?;
    if let Some(lm) = last_match {
        record_last(cx, s, lm)?;
    } else if let Some(whole) = last_whole {
        record_last(cx, s, last::Last::from_whole(whole))?;
    }
    Ok(array)
}
