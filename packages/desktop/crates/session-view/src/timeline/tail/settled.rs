//! Settled turn footers (`settled_tail`) and shared footer widgets for `TurnTail` / `TurnFooter`.

use opencode_kit::model::{Message, Part, Transcript};
use rune::{El, Icon, PopupMenu, Tx, icon, row, text};
use rune_theme_opencode::icons as ic;

use super::super::parts::{META, reply_meta, settled_hover, sources_of};
use super::{render_turn_media, turn_footer_info};
use crate::TimelineHost;
use crate::focus::FocusExt as _;
use crate::palette::Pal;
use crate::style::{INSTANT, interrupted_label};
use crate::working::{COPY, COPY_AT, COPY_GLYPH};

/// One lane, one footer, two sibling Live owners. Empty slots are inert but
/// never leave the tree: Rune follows the node path *and* the Live source.
#[allow(clippy::too_many_arguments)]
pub(super) fn footer<S: TimelineHost>(
    s: &S, p: &Pal, t: &Transcript, reply: Option<usize>, sources: Option<&crate::sources_chip::Chip>,
    interrupted: bool, shown: bool, keep_copy: bool, tracks: Option<&crate::working::Fades>,
    mask: Option<[bool; 3]>, y: f32,
) -> El {
    let leaving = mask.is_some_and(|m| m[2]);
    let label = interrupted || mask.is_some_and(|m| m[1]);
    // Put the persistent label before the hover-only controls. Copy may still be
    // waiting for the last text, or hidden on an older reply.
    let mut tail = row().key("tail").h(COPY).frame_motion(INSTANT);
    if label { tail = tail.child(interrupted_label(p)); }
    let mut items = row().key("reply-footer-items").h(COPY).gap(4.0).center_y().frame_motion(INSTANT);
    if let Some(i) = reply {
        let chip = sources.filter(|_| shown || leaving).map(|c| crate::sources_chip::chip(s, p, c));
        let button = copy_button(s, p, &t.session, t.messages[i].id(), shown);
        let speak = speak_button(s, p, &t.session, t.messages[i].id(), shown);
        let speed = speed_chip(s, p);
        let margin = if chip.is_some() { 4.0 } else if label { 0.0 } else { COPY_AT.0 };
        let mut content = row().key("actions").h(COPY).gap(4.0).center_y()
            .child(button.ml(margin)).child(speak).child(speed);
        if shown || leaving {
            let meta = reply_meta(s, t, i);
            if !meta.is_empty() { content = content.child(meta_row(p, meta)); }
        }
        items = items.children(chip).child(if keep_copy { content } else { crate::style::hover_reveal(content) });
    }
    if let Some(f) = tracks {
        let delay = f.handoff_delay(s.working_state().poll_clock());
        items = items.live_opacity(f.footer.binding_after(delay));
        tail = tail.live_opacity(f.interrupted.binding_after(delay));
    } else {
        items = items.opacity(if shown { 1.0 } else { 0.0 }).opacity_motion(INSTANT);
        tail = tail.opacity(if interrupted { 1.0 } else { 0.0 }).opacity_motion(INSTANT);
    }
    if !shown { items = items.inert().a11y_hidden(); }
    if !interrupted { tail = tail.inert().a11y_hidden(); }
    row().key("reply-footer").h(COPY).gap(if label && reply.is_some() { 4.0 } else { 0.0 }).center_y()
        .frame_motion(INSTANT).child(tail).child(items).pin(Some(0.0), Some(y), Some(0.0), None)
}

#[allow(clippy::too_many_arguments)]
pub fn settled_tail<S: TimelineHost>(s: &S, p: &Pal, t: &Transcript, reply: Option<usize>, anchor: usize, interrupted: bool, sources: bool, keep_copy: bool) -> El {
    let prompt = t.messages[..=anchor].iter().rev().find(|m| matches!(m, Message::User { .. } | Message::Note { .. }));
    let key = format!("tail-{}", prompt.unwrap_or(&t.messages[anchor]).id());
    sealed_row(s, p, t, &key, reply, anchor, interrupted, sources, keep_copy, 0.0)
}

#[allow(clippy::too_many_arguments)]
pub(in crate::timeline) fn sealed_row<S: TimelineHost>(
    s: &S, p: &Pal, t: &Transcript, row_key: &str, reply: Option<usize>, anchor: usize,
    interrupted: bool, sources: bool, keep_copy: bool, extra: f32,
) -> El {
    let sources = reply.filter(|_| sources && !interrupted).and_then(|i| sources_of(s, t, i));
    let hover_id = t.messages[reply.unwrap_or(anchor)].id();
    let sealing = s.working_state().sealed_footer(&t.session, row_key);
    let tracks = sealing.map(|(f, _, _)| f);
    let mask = sealing.map(|(f, key, _)| f.visible_mask(key));
    let shown = reply.is_some() && sealing.is_none_or(|(_, _, landed)| landed)
        && !s.line_hold().is_draining(&t.session, hover_id);
    let (y, height) = super::geometry(t, reply, sources.is_some(), interrupted, extra);
    let h = if reply.is_none() { height } else { y + COPY };
    let mut lane = rune::el().w_full().h(h).frame_motion(INSTANT).opacity_motion(INSTANT)
        .hover_group_shared(settled_hover(hover_id)).hover_group_focus().hover_motion(INSTANT, INSTANT);
    if let Some((f, key, _)) = sealing {
        let activity = f.activity.borrow();
        let drawn = f.working.is_visible_for(key);
        let hint = super::status_hint(s, p, &t.session, row_key, &activity);
        if drawn || hint.is_some() {
            lane = lane.child(super::status_row(s, p, &t.session, row_key, &activity, false, drawn, false, hint, false, Some(f)));
        }
    }
    if reply.is_none() && !interrupted { return super::wrap_tail(lane, None, Vec::new()); }
    let lane = lane.child(footer(s, p, t, reply, sources.as_ref(), interrupted, shown, keep_copy, tracks, mask, y));
    let plugin_footer = if s.message_footer_version() != 0 {
        turn_footer_info(t, reply.unwrap_or(anchor), true).map_or_else(Vec::new, |info| s.message_footer(p, &info))
    } else {
        Vec::new()
    };
    let turn_media = if !interrupted { reply.and_then(|i| render_turn_media(s, p, t, i)) } else { None };
    super::wrap_tail(lane, turn_media, plugin_footer)
}

/// The 20 pt Copy icon button: wired for press when `enabled`, inert placeholder while hidden so
/// its fade stays bound on the active lane.
pub(super) fn copy_button<S: TimelineHost>(s: &S, p: &Pal, session: &str, id: &str, enabled: bool) -> El {
    let copy_key = format!("copy-{id}");
    let button = row().key("copy").role("button").label_static(opencode_i18n::t!("ui.message.copyResponse"))
        .size(COPY, COPY).center().radius(4.0)
        .child(crate::copied::glyph(s, &copy_key, COPY_GLYPH, p.icon_muted));
    if enabled { copy_press(s, p, button, session, id, copy_key) } else { button.inert().a11y_hidden() }
}

/// Speaker glyph for the read-aloud button (legacy `tts-button.js` SPEAK_ICON).
const SPEAK_ICON: Icon = Icon {
    name: "tts-speak",
    view: 24.0,
    body: r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

/// Read-aloud speeds the speed chip cycles through (legacy `RATES`).
const TTS_SPEEDS: [f32; 3] = [1.0, 1.5, 2.0];

/// The 20 pt speaker button: press reads this reply aloud (stop state swaps to the stop
/// glyph while *this* message is being read). Inert placeholder while hidden so its fade
/// stays bound on the active lane.
pub(super) fn speak_button<S: TimelineHost>(s: &S, p: &Pal, session: &str, id: &str, enabled: bool) -> El {
    let speaking = s.speaking().as_deref() == Some(id);
    let label = if speaking { "Stop" } else { "Read aloud" };
    let button = row().key("tts").role("button").label_static(label)
        .size(COPY, COPY).center().radius(4.0)
        .child(icon(if speaking { &ic::STOP } else { &SPEAK_ICON }, COPY_GLYPH).color(p.icon_muted));
    if enabled { speak_press(s, p, button, session, id) } else { button.inert().a11y_hidden() }
}

/// Speed multiplier chip: press opens a dropdown of multipliers (the current one checked);
/// while something is reading, the pick applies live (cancel-and-resume at the new speed,
/// as legacy did).
pub(super) fn speed_chip<S: TimelineHost>(s: &S, p: &Pal) -> El {
    let speed = s.tts_speed();
    let label = format!("{}x", speed);
    let button = row().key("tts-speed").role("button")
        .label_static("Read-aloud speed")
        .size(COPY, COPY).center().radius(4.0)
        .child(text(&label).font(META).color(p.icon_muted));
    speed_press(s, p, button, speed)
}

/// Wire the speaker button: stop when *this* reply is being read, else read it at the
/// current speed (the engine cancels any other reading). Text extraction mirrors
/// `copy_press` (landed assistant text only).
fn speak_press<S: TimelineHost>(s: &S, p: &Pal, button: El, session: &str, id: &str) -> El {
    let (session, id) = (session.to_owned(), id.to_owned());
    let speaking = s.speaking().as_deref() == Some(id.as_str());
    let mut button = button.help(if speaking { "Stop" } else { "Read aloud" }).help_above();
    if speaking { button = button.help_open(true); }
    button.focus_inset(p).hover(p.hover).press(p.pressed).hover_motion(INSTANT, INSTANT)
        .on_press(move |s: &mut S, tx: &mut Tx| {
            if s.line_hold().is_draining(&session, &id) || s.working_state().waiting_for_reply(&session, &id) { return; }
            if s.speaking().as_deref() == Some(id.as_str()) {
                s.stop_speaking();
                tx.instant();
                return;
            }
            let speed = s.tts_speed();
            let text = s
                .with_transcript(&session, |t| {
                    t.messages.iter().find(|m| m.id() == id).and_then(|m| match m {
                        Message::Assistant(a) => Some(
                            a.parts
                                .iter()
                                .filter_map(|part| match part {
                                    Part::Text { text } => Some(text.as_cow()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n\n"),
                        ),
                        _ => None,
                    })
                })
                .flatten();
            if let Some(body) = text {
                s.speak(&id, body, speed);
                tx.instant();
            }
        })
}

/// Wire the speed chip: press opens a native dropdown of multipliers with the current one
/// checked; picking one applies it live (the engine cancels and resumes the reading at the
/// new multiplier).
fn speed_press<S: TimelineHost>(_s: &S, p: &Pal, button: El, speed: f32) -> El {
    button.help(format!("Read aloud at {}x; press to change speed", speed))
        .help_above()
        .focus_inset(p).hover(p.hover).press(p.pressed).hover_motion(INSTANT, INSTANT)
        .on_press(move |s: &mut S, tx: &mut Tx| {
            let current = s.tts_speed();
            let menu = PopupMenu::picker(
                TTS_SPEEDS.iter().map(|v| (format!("{}x", v), format!("{}x", v))),
                &format!("{}x", current),
            );
            tx.popup_menu(menu, "tts-speed", move |s: &mut S, picked, tx| {
                if let Some(id) = picked.and_then(|id| id.strip_suffix('x')).and_then(|id| id.parse::<f32>().ok()) {
                    s.set_tts_speed(id);
                    tx.instant();
                }
            });
        })
}

/// The footer's "Model · 1s", faint, with optional sent-time tooltip on duration (`opencode#67995`).
pub(super) fn meta_row(p: &Pal, items: Vec<(String, bool, Option<String>)>) -> El {
    let mut r = row().key("meta").h(COPY).gap(4.0).center_y().a11y_hidden();
    for (k, (label, variant, tooltip)) in items.into_iter().enumerate() {
        if k > 0 && !variant {
            r = r.child(text("\u{00b7}").key(format!("sep{k}")).font(META).color(p.faint));
        }
        let item = text(label).key(format!("item{k}")).font(META).color(p.faint);
        let item = match tooltip {
            Some(tip) => item.help(tip).help_above(),
            None => item,
        };
        r = r.child(item);
    }
    crate::style::hover_reveal(r)
}

/// Match packages/session-ui/src/timeline-next/row.tsx: only copy landed reply text.
/// Input can be dispatched against the previous frame as a late delta arrives.
fn copy_press<S: TimelineHost>(s: &S, p: &Pal, button: El, session: &str, id: &str, copy_key: String) -> El {
    let done = crate::copied::is_copied(s, &copy_key);
    let label = if done { opencode_i18n::t!("ui.message.copied") } else { opencode_i18n::t!("ui.message.copyResponse") };
    let (session, id) = (session.to_owned(), id.to_owned());
    button.label_static(label).help(label).help_above().help_open(done)
        .focus_inset(p).hover(p.hover).press(p.pressed).hover_motion(INSTANT, INSTANT)
        .on_press(move |s: &mut S, tx: &mut Tx| {
            if s.line_hold().is_draining(&session, &id) || s.working_state().waiting_for_reply(&session, &id) { return; }
            let copied = s
                .with_transcript(&session, |t| {
                    t.messages.iter().find(|m| m.id() == id).and_then(|m| match m {
                        Message::Assistant(a) => Some(
                            a.parts
                                .iter()
                                .filter_map(|part| match part {
                                    Part::Text { text } => Some(text.as_cow()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n\n"),
                        ),
                        _ => None,
                    })
                })
                .flatten();
            if let Some(body) = copied {
                tx.copy(body);
                crate::copied::mark_copied(s, copy_key.clone(), tx);
            }
        })
}
