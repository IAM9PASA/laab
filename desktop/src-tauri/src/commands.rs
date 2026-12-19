//! Tauri commands called by the React frontend.

use std::collections::HashMap;
use std::sync::Arc;

use line_rs::client::{MessageInput, ReactionType};
use line_rs::obs::{MediaOptions, ObjType, ObsFile};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::convert;
use crate::line;
use crate::model::{
    ChatMember, MentionSpan, Message, SearchHit, SearchKind, Session, Sticker, StickerPack,
    Workspace,
};
use crate::state::{AppState, now_ms};
use crate::store::{Bookmark, Draft};

type S<'a> = State<'a, Arc<AppState>>;
type R<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Reports a failed send (its kind only) and returns the error text.
fn send_failed(state: &AppState, action: crate::usage::Action, e: impl Into<line_rs::Error>) -> String {
    let e = e.into();
    // Kept on this Mac, so a problem report the user sends can show why.
    // `full_message` adds the causes, such as the timeout behind "error
    // sending request".
    tracing::warn!("{} failed: {}", action.name(), e.full_message());
    crate::analytics::failed_with(state, crate::analytics::Failure::Send(action), &e);
    // line-rs opens each encrypted message as its recipients would before
    // sending it, and refuses one they couldn't read.
    if matches!(&e, line_rs::Error::Crypto(m) if m.contains("E2EE self-check failed")) {
        return "ผู้รับจะเปิดข้อความที่เข้ารหัสนี้ไม่ได้ จึงยังไม่ได้ส่ง ลองออกจากระบบแล้วเข้าสู่ระบบใหม่".into();
    }
    e.to_string()
}

#[tauri::command]
pub fn session(state: S<'_>) -> Session {
    state.session()
}

#[tauri::command]
pub async fn login_qr(state: S<'_>) -> R<()> {
    let s = state.inner().clone();
    tokio::spawn(async move {
        let _ = line::login_qr(s).await;
    });
    Ok(())
}

#[tauri::command]
pub async fn logout(state: S<'_>) -> R<()> {
    line::logout(state.inner().clone()).await;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatList {
    chats: Vec<crate::model::Chat>,
    workspaces: Vec<Workspace>,
    pins: HashMap<String, Vec<String>>,
}

#[tauri::command]
pub fn chats(state: S<'_>) -> R<ChatList> {
    let mut store = state.store();
    let mut chats = store.chats().map_err(err)?;
    // Old rows stored "(LINE emoji)" as plain text; redraw from the last message.
    for chat in &mut chats {
        if !chat.preview.contains("(LINE emoji)") {
            continue;
        }
        let Some(last) = store.messages(&chat.id, 1).ok().and_then(|mut m| m.pop()) else {
            continue;
        };
        let next = convert::preview_line(&last);
        if next == chat.preview {
            continue;
        }
        chat.preview = next;
        let _ = store.upsert_chats(std::slice::from_ref(chat));
    }
    Ok(ChatList {
        chats,
        workspaces: store.workspaces().map_err(err)?,
        pins: store.pins().map_err(err)?,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    name: String,
    picture: Option<String>,
}

#[tauri::command]
pub fn people(state: S<'_>) -> R<HashMap<String, Person>> {
    Ok(state
        .store()
        .people()
        .map_err(err)?
        .into_iter()
        .map(|(mid, (name, picture))| (mid, Person { name, picture }))
        .collect())
}

/// Friends and official accounts the user added, by name.
#[tauri::command]
pub fn friends(state: S<'_>) -> R<Vec<crate::model::Friend>> {
    state.store().friends().map_err(err)
}

#[tauri::command]
pub fn messages(state: S<'_>, chat_id: String, limit: Option<usize>) -> R<Vec<Message>> {
    let me = state.my_mid();
    let mut list = state
        .store()
        .messages(&chat_id, limit.unwrap_or(400))
        .map_err(err)?;
    for m in &mut list {
        m.mentions_me = m
            .mentions
            .iter()
            .any(|s| s.all || s.mid.as_deref() == Some(me.as_str()));
    }
    Ok(list)
}

#[tauri::command]
pub fn reads(state: S<'_>, chat_id: String) -> R<HashMap<String, String>> {
    state.store().reads(&chat_id).map_err(err)
}

#[tauri::command]
pub async fn members(state: S<'_>, chat_id: String, force: Option<bool>) -> R<Vec<ChatMember>> {
    let s = state.inner().clone();
    if s.demo {
        return s.store().members(&chat_id).map_err(err);
    }
    line::load_members(&s, &chat_id, force.unwrap_or(false))
        .await
        .map_err(err)
}

/// The main window tells us which chat it shows, so banners and unread
/// counts skip it.
#[tauri::command]
pub fn set_focus(state: S<'_>, chat_id: Option<String>, active: bool) {
    let mut f = state.focus.lock().unwrap();
    f.chat = chat_id;
    f.active = active;
}

/// What [`open_chat`] returns for the timeline unread divider.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenChatResult {
    /// Message id for the divider, if any.
    pub unread_from: Option<String>,
    /// True when that id was a stored Discord-style anchor (clear on catch-up).
    pub from_anchor: bool,
}

/// Opening a chat: clear LINE unread and the chat-list mark, acknowledge,
/// then fetch fresh history, read status and members in the background.
/// Prefers a stored Discord-style `unread_from`; else the first of LINE's
/// unread count (`from_anchor` false).
#[tauri::command]
pub async fn open_chat(state: S<'_>, chat_id: String) -> R<OpenChatResult> {
    crate::usage::hit(crate::usage::Action::OpenedChat);
    let s = state.inner().clone();
    let row = s.store().chat(&chat_id).ok().flatten();
    let unread = row.as_ref().map_or(0, |c| c.unread);
    let had_unread = unread > 0;
    // Prefer the local Discord-style anchor; it survives this open.
    let (target, from_anchor) = match row.and_then(|c| c.unread_from) {
        Some(id) => (Some(id), true),
        None => (
            s.store().first_unread(&chat_id, unread).map_err(err)?,
            false,
        ),
    };
    let unmarked = s.store().set_marked_unread(&chat_id, false).map_err(err)?;
    if had_unread {
        s.store().set_unread(&chat_id, 0).map_err(err)?;
    }
    if had_unread || unmarked {
        s.chats_changed();
    }
    if s.demo {
        return Ok(OpenChatResult {
            unread_from: target,
            from_anchor,
        });
    }
    tokio::spawn(async move {
        let _ = line::fetch_history(&s, &chat_id).await;
        // Messages that could not be decrypted get another try.
        if let Some(l) = s.line().await {
            line::retry_undecrypted(&s, &l, Some(&chat_id)).await;
        }
        acknowledge(&s, &chat_id).await;
        let _ = line::read_status(&s, &chat_id).await;
        crate::actions::prefetch_calendars(&s, Some(&chat_id)).await;
        if chat_id.starts_with('c') || chat_id.starts_with('r') {
            let _ = line::load_members(&s, &chat_id, false).await;
        }
    });
    Ok(OpenChatResult {
        unread_from: target,
        from_anchor,
    })
}

async fn acknowledge(state: &Arc<AppState>, chat_id: &str) {
    let Some(l) = state.line().await else { return };
    let last = state
        .store()
        .messages(chat_id, 1)
        .ok()
        .and_then(|mut m| m.pop());
    if let Some(last) = last {
        let _ = l.chat(chat_id).mark_as_read(&last.id).await;
    }
}

/// Clear LINE unread and the chat-list mark, and send a read receipt.
/// `keep_unread_from` leaves a Discord-style anchor in place (app came back
/// to the foreground while the divider is still showing).
#[tauri::command]
pub async fn mark_read(state: S<'_>, chat_id: String, keep_unread_from: Option<bool>) -> R<()> {
    let s = state.inner().clone();
    let _ = s.store().set_unread(&chat_id, 0);
    let _ = s.store().set_marked_unread(&chat_id, false);
    if !keep_unread_from.unwrap_or(false) {
        let _ = s.store().set_unread_from(&chat_id, None);
    }
    s.chats_changed();
    if !s.demo {
        acknowledge(&s, &chat_id).await;
        let _ = line::read_status(&s, &chat_id).await;
    }
    Ok(())
}

/// LAAB's "mark as unread". With `message_id`, Discord-style unread from that
/// message (divider + badge, survives reopen). Without, a chat-list dot that
/// clears on open. LINE has no such state, so nothing is sent.
#[tauri::command]
pub fn mark_unread(state: S<'_>, chat_id: String, message_id: Option<String>) -> R<()> {
    let changed = if let Some(id) = message_id {
        match state.store().message(&id).map_err(err)? {
            Some(m) if m.chat_id == chat_id => {}
            Some(_) => return Err("message is not in that chat".into()),
            None => return Err(format!("no message {id} in LAAB").into()),
        }
        let anchored = state
            .store()
            .set_unread_from(&chat_id, Some(&id))
            .map_err(err)?;
        // A message anchor replaces the plain chat-list mark.
        let unmarked = state
            .store()
            .set_marked_unread(&chat_id, false)
            .map_err(err)?;
        anchored || unmarked
    } else {
        state
            .store()
            .set_marked_unread(&chat_id, true)
            .map_err(err)?
    };
    if changed {
        state.chats_changed();
    }
    Ok(())
}

#[tauri::command]
pub async fn refresh(state: S<'_>, full: Option<bool>) -> R<()> {
    crate::usage::hit(crate::usage::Action::Refreshed);
    let s = state.inner().clone();
    if s.demo {
        return Ok(());
    }
    line::refresh_chats(&s, full.unwrap_or(true))
        .await
        .map_err(|e| {
            crate::analytics::failed_with(&s, crate::analytics::Failure::Sync, e.as_ref());
            e.to_string()
        })
}

#[tauri::command]
pub async fn reload_chat(state: S<'_>, chat_id: String) -> R<()> {
    let s = state.inner().clone();
    if s.demo {
        return Ok(());
    }
    line::fetch_history(&s, &chat_id)
        .await
        .map(|_| ())
        .map_err(err)
}

fn local_message(
    state: &AppState,
    chat_id: &str,
    text: &str,
    mentions: Vec<MentionSpan>,
) -> Message {
    Message {
        id: format!("local-{}", now_ms() as u64),
        chat_id: chat_id.into(),
        text: text.into(),
        content_type: "NONE".into(),
        created_time: now_ms(),
        mine: true,
        sender_id: Some(state.my_mid()),
        mentions,
        ..Default::default()
    }
}

fn store_sent(state: &AppState, msg: &Message) {
    let _ = state.store().upsert_messages(std::slice::from_ref(msg));
    line::refresh_preview(state, &msg.chat_id);
    state.messages_changed(&msg.chat_id);
}

/// A new `reqSeq` for [`send_text`], from line-rs's counter. The composer
/// takes one per message and sends it again on Retry, so LINE can tell a
/// retry from a new message when the first try's answer was lost.
#[tauri::command]
pub async fn new_req_seq(state: S<'_>) -> R<i64> {
    let s = state.inner().clone();
    if s.demo {
        return Ok(0);
    }
    let l = s.line().await.ok_or("not_logged_in")?;
    l.client.base.get_reqseq("talk").await.map_err(err)
}

#[tauri::command]
pub async fn send_text(
    state: S<'_>,
    chat_id: String,
    text: String,
    mentions: Vec<MentionSpan>,
    reply_to: Option<String>,
    req_seq: Option<i64>,
    silent: Option<bool>,
) -> R<Message> {
    let s = state.inner().clone();
    if s.demo {
        let mut m = local_message(&s, &chat_id, &text, mentions);
        m.reply_to = reply_to;
        store_sent(&s, &m);
        return Ok(m);
    }
    let l = s.line().await.ok_or("not_logged_in")?;
    let mut input = MessageInput::text(text.clone());
    if let Some(id) = reply_to.clone() {
        input = input.reply_to(id);
    }
    if let Some(meta) = convert::mention_metadata(&mentions) {
        input = input.metadata("MENTION", meta);
    }
    if let Some(seq) = req_seq {
        input = input.req_seq(seq);
    }
    // Without a notification on the others' devices (`NOTIFICATION_DISABLED`).
    input = input.silent(silent.unwrap_or(false));
    let sent = l
        .client
        .send_message(&chat_id, input)
        .await
        .map_err(|e| send_failed(&s, crate::usage::Action::SentText, e))?;
    crate::usage::hit(crate::usage::Action::SentText);
    let mut m = convert::message_from_json(&line::message_json(&sent.raw), &l.me, true)
        .unwrap_or_else(|| local_message(&s, &chat_id, &text, mentions.clone()));
    // The send response may omit what we sent.
    m.chat_id = chat_id.clone();
    m.mine = true;
    if m.text.is_empty() {
        m.text = text;
    }
    if m.mentions.is_empty() {
        m.mentions = mentions;
    }
    if m.reply_to.is_none() {
        m.reply_to = reply_to;
    }
    if m.created_time <= 0.0 {
        m.created_time = now_ms();
    }
    store_sent(&s, &m);
    Ok(m)
}

#[tauri::command]
pub async fn send_emoji(state: S<'_>, chat_id: String, emoji_id: String) -> R<Message> {
    let s = state.inner().clone();
    let input = crate::emoji::input(&emoji_id)?;
    let text = input.text.clone().unwrap_or_default();
    let metadata = input.content_metadata.clone();
    let mut m = if s.demo {
        local_message(&s, &chat_id, &text, vec![])
    } else {
        let l = s.line().await.ok_or("not_logged_in")?;
        let sent = l
            .client
            .send_message(&chat_id, input)
            .await
            .map_err(|e| send_failed(&s, crate::usage::Action::SentText, e))?;
        crate::usage::hit(crate::usage::Action::SentText);
        convert::message_from_json(&line::message_json(&sent.raw), &l.me, true)
            .unwrap_or_else(|| local_message(&s, &chat_id, &text, vec![]))
    };
    // Send responses can omit text/metadata. Preserve the native emoji locally.
    m.chat_id = chat_id;
    m.mine = true;
    m.text = text;
    m.content_type = "NONE".into();
    m.metadata.extend(metadata);
    if m.created_time <= 0.0 {
        m.created_time = now_ms();
    }
    store_sent(&s, &m);
    Ok(m)
}

#[tauri::command]
pub async fn send_sticker(state: S<'_>, chat_id: String, sticker: Sticker, silent: Option<bool>) -> R<()> {
    let s = state.inner().clone();
    if s.demo {
        return Err("ต้องเข้าสู่ระบบ LINE ก่อนส่งสติกเกอร์".into());
    }
    let l = s.line().await.ok_or("not_logged_in")?;
    let version = sticker.version.clone().unwrap_or_else(|| "1".into());
    let input =
        MessageInput::sticker(&sticker.package_id, &sticker.sticker_id, &version).e2ee(false).silent(silent.unwrap_or(false));
    let sent = l.client.send_message(&chat_id, input).await.map_err(|e| {
        let owned = e.error_code() != Some(line_rs::ErrorCode::UserNotStickerOwner);
        let text = send_failed(&s, crate::usage::Action::SentSticker, e);
        if owned { text } else { "sticker_not_owned".to_string() }
    })?;
    crate::usage::hit(crate::usage::Action::SentSticker);
    crate::stickers::remember(&s, &sticker);
    if let Some(mut m) = convert::message_from_json(&line::message_json(&sent.raw), &l.me, true) {
        m.chat_id = chat_id;
        m.mine = true;
        m.content_type = "STICKER".into();
        m.sticker_id = Some(sticker.sticker_id);
        m.sticker_package = Some(sticker.package_id);
        if m.created_time <= 0.0 {
            m.created_time = now_ms();
        }
        store_sent(&s, &m);
    }
    Ok(())
}

#[tauri::command]
pub async fn stickers(state: S<'_>) -> R<Vec<StickerPack>> {
    let s = state.inner().clone();
    if s.demo {
        return Err("ต้องเข้าสู่ระบบ LINE ก่อนใช้สติกเกอร์".into());
    }
    crate::stickers::list(&s).await.map_err(err)
}

/// The preview card of a link in a message, from LINE's preview service
/// (cached); `None` when there is none to show.
#[tauri::command]
pub async fn link_preview(state: S<'_>, url: String) -> R<Option<crate::preview::LinkPreview>> {
    Ok(crate::preview::get(state.inner(), &url).await)
}

/// One owned package with all its stickers, loaded when the picker opens it.
#[tauri::command]
pub async fn sticker_pack(id: String, name: String, version: Option<String>) -> R<StickerPack> {
    crate::stickers::pack(&id, &name, version.as_deref().unwrap_or("1"))
        .await
        .map_err(err)
}

/// A file [`send_files`] couldn't send, and why, in Thai.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FileFailure {
    pub path: String,
    pub error: String,
}

/// How a file goes to LINE, by its extension: photos, GIFs (animated),
/// videos and audio clips as media, anything else as a file.
fn media_kind(ext: &str) -> ObjType {
    match ext {
        "jpg" | "jpeg" | "png" | "webp" | "heic" => ObjType::Image,
        "gif" => ObjType::Gif,
        "mp4" | "mov" | "m4v" => ObjType::Video,
        "m4a" | "aac" | "mp3" => ObjType::Audio,
        _ => ObjType::File,
    }
}

/// What to tell the user when LINE won't take a file this big.
fn too_large(kind: ObjType) -> String {
    match kind {
        ObjType::Video => "วิดีโอใหญ่เกิน 200MB ส่งเป็นวิดีโอไม่ได้".into(),
        _ => "ไฟล์ใหญ่เกิน 1GB ส่งไม่ได้".into(),
    }
}

/// An audio clip's length, from macOS's `afinfo`. LINE shows a clip sent
/// without one as 0:00.
/// Outside macOS: an MP4/M4A clip's length from its `mvhd` box. Other
/// formats get none.
#[cfg(not(target_os = "macos"))]
async fn audio_duration_ms(path: &std::path::Path) -> Option<u64> {
    let data = tokio::fs::read(path).await.ok()?;
    mp4_duration_ms(&data)
}

/// The movie length in an MP4 file's `moov/mvhd` box.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn mp4_duration_ms(data: &[u8]) -> Option<u64> {
    fn boxes(mut d: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
        std::iter::from_fn(move || {
            if d.len() < 8 {
                return None;
            }
            let mut size = u32::from_be_bytes(d[0..4].try_into().ok()?) as u64;
            let kind: [u8; 4] = d[4..8].try_into().ok()?;
            let mut head = 8;
            if size == 1 {
                size = u64::from_be_bytes(d.get(8..16)?.try_into().ok()?);
                head = 16;
            } else if size == 0 {
                size = d.len() as u64;
            }
            let size = usize::try_from(size).ok().filter(|&s| s >= head && s <= d.len())?;
            let body = &d[head..size];
            d = &d[size..];
            Some((kind, body))
        })
    }
    let moov = boxes(data).find(|(k, _)| k == b"moov")?.1;
    let mvhd = boxes(moov).find(|(k, _)| k == b"mvhd")?.1;
    let be32 = |at: usize| Some(u32::from_be_bytes(mvhd.get(at..at + 4)?.try_into().ok()?) as u64);
    let (scale, length) = match *mvhd.first()? {
        0 => (be32(12)?, be32(16)?),
        1 => (be32(20)?, u64::from_be_bytes(mvhd.get(24..32)?.try_into().ok()?)),
        _ => return None,
    };
    (scale > 0 && length > 0).then(|| length * 1000 / scale)
}

#[cfg(target_os = "macos")]
async fn audio_duration_ms(path: &std::path::Path) -> Option<u64> {
    let out = tokio::process::Command::new("/usr/bin/afinfo")
        .arg(path)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let secs: f64 = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("estimated duration:"))?
        .trim()
        .trim_end_matches("sec")
        .trim()
        .parse()
        .ok()?;
    (secs.is_finite() && secs > 0.0).then(|| (secs * 1000.0).round() as u64)
}

fn file_name(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
}

fn file_kind(path: &str) -> ObjType {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    media_kind(&ext)
}

/// A file dragged onto a chat, as the tray above the message box shows it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DroppedFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    /// `image`, `video` or `file`.
    pub kind: &'static str,
}

/// Name, size and kind of files dragged onto a chat; folders and files that
/// can't be read are left out. Their pictures may then be shown through
/// `media://…/dropped`.
#[tauri::command]
pub fn dropped_files(state: S<'_>, paths: Vec<String>) -> Vec<DroppedFile> {
    let mut allowed = state.dropped.lock().unwrap_or_else(|e| e.into_inner());
    if allowed.len() > 500 {
        allowed.clear();
    }
    paths
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
            let kind = match file_kind(&path) {
                ObjType::Image | ObjType::Gif => "image",
                ObjType::Video => "video",
                _ => "file",
            };
            allowed.insert(std::path::PathBuf::from(&path));
            Some(DroppedFile {
                name: file_name(&path).to_string(),
                size: meta.len(),
                kind,
                path,
            })
        })
        .collect()
}

/// One step of sending a pick: a file alone, or photos as one group.
#[derive(Debug, PartialEq)]
enum SendStep {
    One(usize),
    Group(Vec<usize>),
}

/// How a pick goes out: two or more photos go together as one photo group
/// where the first of them was; everything else
/// one by one, in order. GIFs go alone, as moving pictures.
fn send_plan(paths: &[String]) -> Vec<SendStep> {
    let photos: Vec<usize> = (0..paths.len())
        .filter(|&i| file_kind(&paths[i]) == ObjType::Image)
        .collect();
    let mut steps = Vec::new();
    for i in 0..paths.len() {
        if photos.len() < 2 || !photos.contains(&i) {
            steps.push(SendStep::One(i));
        } else if photos[0] == i {
            steps.push(SendStep::Group(photos.clone()));
        }
    }
    steps
}

/// A file read and ready to send.
struct Prepared {
    name: String,
    kind: ObjType,
    file: ObsFile,
    opts: MediaOptions,
}

/// Read `path` and work out what LINE expects with it: a photo's size,
/// a photo's size and thumbnail, a video's length and thumbnail, an audio
/// clip's length.
async fn prepare_file(s: &AppState, path: &str, silent: bool) -> Result<Prepared, String> {
    let p = std::path::Path::new(path);
    let name = file_name(path).to_string();
    let kind = file_kind(path);
    // Checked before reading, so a huge file isn't loaded only to be refused.
    if let Ok(meta) = tokio::fs::metadata(p).await
        && line_rs::obs::check_media_size(kind, meta.len() as usize).is_err()
    {
        crate::analytics::failed(s, crate::analytics::Failure::Send(crate::usage::Action::SentFile), "too large");
        return Err(format!("{name}: {}", too_large(kind)));
    }
    let data = tokio::fs::read(p).await.map_err(|e| {
        let text = send_failed(s, crate::usage::Action::SentFile, e);
        format!("เปิด {name} ไม่ได้: {text}")
    })?;
    let mut opts = MediaOptions::new().silent(silent);
    match kind {
        ObjType::Gif => opts = opts.animated(true),
        ObjType::Image => {
            let probe = crate::probe::image(p).await;
            if let (Some(w), Some(h)) = (probe.width, probe.height) {
                opts = opts.size(w, h);
            }
            // Uploaded as the photo's `ud-preview` instead of the photo itself.
            if let Some(jpeg) = probe.preview {
                opts = opts.preview(jpeg);
            }
        }
        ObjType::Video => {
            let probe = crate::probe::video(p).await;
            if let Some(ms) = probe.duration_ms {
                opts = opts.duration_ms(ms);
            }
            if let Some(jpeg) = probe.preview {
                opts = opts.preview(jpeg);
            }
        }
        ObjType::Audio => {
            if let Some(ms) = audio_duration_ms(p).await {
                opts = opts.duration_ms(ms);
            }
        }
        ObjType::File => {}
    }
    let file = ObsFile::new(data).name(name.clone());
    Ok(Prepared { name, kind, file, opts })
}

/// Count a sent file, or say in Thai why it wasn't sent.
fn sent_result(
    s: &AppState,
    name: &str,
    kind: ObjType,
    res: line_rs::Result<line_rs::obs::SentMedia>,
) -> Result<(), String> {
    match res {
        Ok(_) => {
            crate::usage::hit(crate::usage::Action::SentFile);
            Ok(())
        }
        Err(e) => {
            let large = matches!(&e, line_rs::Error::Internal { kind, .. } if kind == "MediaTooLarge");
            let text = send_failed(s, crate::usage::Action::SentFile, e);
            Err(if large { format!("{name}: {}", too_large(kind)) } else { format!("ส่ง {name} ไม่สำเร็จ: {text}") })
        }
    }
}

async fn send_file(s: &AppState, chat: &line_rs::client::Chat, path: &str, silent: bool) -> Result<(), String> {
    let f = prepare_file(s, path, silent).await?;
    let res = chat.send_media_with(f.kind, f.file, f.opts).await;
    sent_result(s, &f.name, f.kind, res)
}

/// Send photos as one photo group; one result per path, in order.
async fn send_photo_group(
    s: &AppState,
    chat: &line_rs::client::Chat,
    paths: &[&String],
    silent: bool,
) -> Vec<Result<(), String>> {
    let mut results: Vec<Result<(), String>> = Vec::with_capacity(paths.len());
    let mut ready = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        match prepare_file(s, path, silent).await {
            Ok(f) => {
                ready.push((i, f));
                results.push(Ok(()));
            }
            Err(e) => results.push(Err(e)),
        }
    }
    let names: Vec<(usize, String)> = ready.iter().map(|(i, f)| (*i, f.name.clone())).collect();
    let images = ready.into_iter().map(|(_, f)| (f.file, f.opts)).collect();
    let sent = chat.send_image_group(images).await;
    for ((i, name), res) in names.into_iter().zip(sent) {
        results[i] = sent_result(s, &name, ObjType::Image, res);
    }
    results
}

/// Sends the files, going on past one that fails, and returns the ones
/// that failed so Retry sends only those. Two or more photos go as one
/// photo group (see [`send_plan`]). `silent`: without a notification on
/// the others' devices.
#[tauri::command]
pub async fn send_files(state: S<'_>, chat_id: String, paths: Vec<String>, silent: Option<bool>) -> R<Vec<FileFailure>> {
    let silent = silent.unwrap_or(false);
    let s = state.inner().clone();
    if s.demo {
        return Err("ต้องเข้าสู่ระบบ LINE ก่อนส่งไฟล์".into());
    }
    let l = s.line().await.ok_or("not_logged_in")?;
    let chat = l.chat(&chat_id);
    let mut failed = Vec::new();
    let mut done = 0;
    for step in send_plan(&paths) {
        match step {
            SendStep::One(i) => {
                done += 1;
                s.status(format!("กำลังส่ง {} ({done}/{})", file_name(&paths[i]), paths.len()));
                if let Err(error) = send_file(&s, &chat, &paths[i], silent).await {
                    failed.push(FileFailure { path: paths[i].clone(), error });
                }
            }
            SendStep::Group(group) => {
                done += group.len();
                s.status(format!("กำลังส่งรูป {} รูป ({done}/{})", group.len(), paths.len()));
                let group: Vec<&String> = group.iter().map(|&i| &paths[i]).collect();
                for (path, res) in group.iter().zip(send_photo_group(&s, &chat, &group, silent).await) {
                    if let Err(error) = res {
                        failed.push(FileFailure { path: (*path).clone(), error });
                    }
                }
            }
        }
    }
    s.status("เชื่อม LINE แล้ว");
    if failed.len() < paths.len() {
        let _ = line::fetch_history(&s, &chat_id).await;
    }
    Ok(failed)
}

/// Sends an image supplied as raw IPC bytes, such as a pasted clipboard image.
#[tauri::command]
pub async fn send_image_bytes(state: S<'_>, request: tauri::ipc::Request<'_>) -> R<()> {
    let s = state.inner().clone();
    if s.demo { return Err("ต้องเข้าสู่ระบบ LINE ก่อนส่งรูป".into()); }
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else { return Err("ไม่พบรูปในคลิปบอร์ด".into()); };
    let header = |key: &str| request.headers().get(key).and_then(|v| v.to_str().ok());
    let chat_id = header("chat-id").ok_or("missing chat id")?.to_string();
    let name = header("file-name")
        .map(|n| url::form_urlencoded::parse(format!("n={n}").as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default())
        .filter(|n| !n.is_empty()).unwrap_or_else(|| "paste.png".to_string());
    let l = s.line().await.ok_or("not_logged_in")?;
    s.status(format!("กำลังส่ง {name}"));
    let chat = l.chat(&chat_id);
    chat.send_image(data.to_vec(), Some(&name)).await.map_err(|e| {
        send_failed(&s, crate::usage::Action::SentFile, e)
    })?;
    crate::usage::hit(crate::usage::Action::SentFile);
    s.status("เชื่อม LINE แล้ว");
    let _ = line::fetch_history(&s, &chat_id).await;
    Ok(())
}

#[tauri::command]
pub async fn download(
    state: S<'_>,
    chat_id: String,
    message_id: String,
    file_name: Option<String>,
) -> R<String> {
    let s = state.inner().clone();
    if let Some(Some(p)) = s
        .store()
        .message(&message_id)
        .map_err(err)?
        .map(|m| m.file_path.or(m.image_path))
        && std::path::Path::new(&p).exists()
    {
        return Ok(p);
    }
    if s.demo {
        return Err("ไม่มีไฟล์ในโหมด demo".into());
    }
    crate::media::download_file(&s, &chat_id, &message_id, file_name)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| match e.to_string().as_str() {
            "file_expired" => "ไฟล์นี้หมดอายุแล้ว ดาวน์โหลดไม่ได้".into(),
            "message_not_found" => "ไม่พบข้อความนี้ ลองเปิดแชตนี้ใหม่แล้วดาวน์โหลดอีกครั้ง".into(),
            other => other.to_string(),
        })
}

/// `NICE`…`OMG`, or `PAID:<productId>:<emojiId>:<version>:<0|1 animated>`.
fn parse_react_arg(name: &str) -> Result<ReactArg, String> {
    if let Some(kind) = ReactionType::from_name(name) {
        return Ok(ReactArg::Predefined(kind));
    }
    let Some(rest) = name.strip_prefix("PAID:") else {
        return Err("bad_reaction".into());
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() < 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err("bad_reaction".into());
    }
    let product_id = parts[0].to_string();
    let emoji_id = parts[1].to_string();
    let version = parts.get(2).and_then(|v| v.parse().ok()).unwrap_or(1_i64);
    let resource_type = if parts.get(3) == Some(&"1") { 2 } else { 1 }; // ANIMATION=2, STATIC=1
    // Same catalog as the emoji / reaction pack picker.
    let catalog: serde_json::Value =
        serde_json::from_str(include_str!("../../src/lib/basicEmoji.json"))
            .map_err(|_| "bad_reaction".to_string())?;
    let expected = catalog["productId"].as_str().unwrap_or_default();
    let count = catalog["count"].as_u64().unwrap_or(0);
    let number = emoji_id.parse::<u64>().map_err(|_| "bad_reaction".to_string())?;
    if product_id != expected || number == 0 || number > count || format!("{number:03}") != emoji_id
    {
        return Err("bad_reaction".into());
    }
    Ok(ReactArg::Paid {
        product_id,
        emoji_id,
        version: version.max(1),
        resource_type,
    })
}

enum ReactArg {
    Predefined(ReactionType),
    Paid {
        product_id: String,
        emoji_id: String,
        version: i64,
        resource_type: i32,
    },
}

/// Set (`Some`) or remove (`None`) our reaction.
#[tauri::command]
pub async fn react(
    state: S<'_>,
    chat_id: String,
    message_id: String,
    reaction: Option<String>,
) -> R<()> {
    crate::usage::hit(crate::usage::Action::Reacted);
    let s = state.inner().clone();
    let me = s.my_mid();
    let previous = s.store().message(&message_id).ok().flatten().and_then(|m| {
        m.reactions
            .into_iter()
            .find(|r| r.user_id == me)
            .map(|r| r.reaction)
    });
    let parsed = match reaction.as_deref() {
        Some(name) => Some(parse_react_arg(name)?),
        None => None,
    };
    line::apply_reaction(&s, &message_id, &me, reaction.as_deref());
    if s.demo {
        return Ok(());
    }
    let result = async {
        let l = s.line().await.ok_or("not_logged_in".to_string())?;
        if !crate::reads::is_numeric_id(&message_id) {
            return Err("bad_message_id".to_string());
        }
        let msg = l.talk_message(&message_id);
        match parsed {
            Some(ReactArg::Predefined(kind)) => msg.react(kind).await.map_err(err),
            Some(ReactArg::Paid {
                product_id,
                emoji_id,
                version,
                resource_type,
            }) => {
                // line-rs's IDL ReactionType only has predefinedReactionType, so
                // schema encode drops paidReactionType. Send field ids on the wire.
                use line_rs::request::Parse;
                use line_rs::thrift::TValue;
                let id: i64 = message_id
                    .parse()
                    .map_err(|_| "bad_message_id".to_string())?;
                let req_seq = l.client.base.get_reqseq("talk").await.map_err(err)?;
                let paid = TValue::Struct(vec![
                    (1, TValue::string(product_id)),
                    (2, TValue::string(emoji_id)),
                    (3, TValue::I32(resource_type)),
                    (4, TValue::I64(version)),
                ]);
                let args = vec![(
                    1,
                    TValue::Struct(vec![
                        (1, TValue::I32(req_seq as i32)),
                        (2, TValue::I64(id)),
                        (3, TValue::Struct(vec![(2, paid)])), // paidReactionType
                    ]),
                )];
                l.client
                    .base
                    .talk()
                    .request("react", args, Parse::Result)
                    .await
                    .map(|_| ())
                    .map_err(err)
            }
            None => msg.cancel_reaction().await.map_err(err),
        }
    }
    .await;
    if let Err(e) = result {
        line::apply_reaction(&s, &message_id, &me, previous.as_deref());
        return Err(format!("ส่ง reaction ไม่สำเร็จ: {e}"));
    }
    let _ = chat_id;
    Ok(())
}

#[tauri::command]
pub async fn set_muted(state: S<'_>, chat_id: String, muted: bool) -> R<()> {
    let s = state.inner().clone();
    let before = s
        .store()
        .chat(&chat_id)
        .ok()
        .flatten()
        .map(|c| c.muted)
        .unwrap_or(false);
    s.store().set_muted(&chat_id, muted).map_err(err)?;
    s.chats_changed();
    if s.demo {
        return Ok(());
    }
    let Some(l) = s.line().await else {
        return Ok(());
    };
    // 1:1 chats: updateNotificationSetting;
    // the legacy contact setting if that fails.
    let result = if chat_id.starts_with('u') {
        match l
            .client
            .base
            .talk()
            .update_notification_setting(&chat_id, muted)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::warn!("updateNotificationSetting: {e}");
                match l.client.get_user(&chat_id).await {
                    Ok(u) => u.set_notification_disabled(muted).await,
                    Err(e) => Err(e),
                }
            }
        }
    } else {
        l.chat(&chat_id).set_muted(muted).await.map(|_| ())
    };
    if let Err(e) = result {
        s.store().set_muted(&chat_id, before).map_err(err)?;
        s.chats_changed();
        return Err(format!("ตั้งค่าการแจ้งเตือนไม่สำเร็จ: {e}"));
    }
    Ok(())
}

#[tauri::command]
pub async fn set_pinned(
    state: S<'_>,
    chat_id: String,
    workspace_id: String,
    pinned: bool,
) -> R<()> {
    state
        .store()
        .set_pinned(pinned, &chat_id, &workspace_id)
        .map_err(err)?;
    state.chats_changed();
    // Pins (not folders) follow to LINE's other devices. Best effort: the
    // call is unverified, and the local pin stands either way.
    if workspace_id == "main" && !state.demo {
        let s = state.inner().clone();
        tokio::spawn(async move {
            if let Err(e) = crate::actions::set_server_pin(&s, &chat_id, pinned).await {
                tracing::warn!("server pin {chat_id}: {e}");
            }
        });
    }
    Ok(())
}

#[tauri::command]
pub fn add_workspace(state: S<'_>, name: String) -> R<Workspace> {
    let w = state.store().add_workspace(name.trim()).map_err(err)?;
    state.chats_changed();
    Ok(w)
}

#[tauri::command]
pub fn create_folder(state: S<'_>, name: String, chat_ids: Vec<String>, from: Option<String>) -> R<Workspace> {
    crate::usage::hit(crate::usage::Action::CreatedFolder);
    let w = state
        .store()
        .create_folder(name.trim(), &chat_ids, from.as_deref())
        .map_err(err)?;
    state.chats_changed();
    Ok(w)
}

#[tauri::command]
pub fn move_to_folder(state: S<'_>, chat_id: String, from: Option<String>, to: Option<String>) -> R<()> {
    state
        .store()
        .move_to_folder(&chat_id, from.as_deref(), to.as_deref())
        .map_err(err)?;
    state.chats_changed();
    Ok(())
}

#[tauri::command]
pub fn rename_folder(state: S<'_>, id: String, name: String) -> R<()> {
    state.store().rename_workspace(&id, name.trim()).map_err(err)?;
    state.chats_changed();
    Ok(())
}

#[tauri::command]
pub fn delete_folder(state: S<'_>, id: String) -> R<()> {
    state.store().delete_workspace(&id).map_err(err)?;
    state.chats_changed();
    Ok(())
}

#[tauri::command]
pub fn search(state: S<'_>, query: String, kinds: Vec<SearchKind>) -> R<Vec<SearchHit>> {
    crate::usage::hit(crate::usage::Action::Searched);
    state.store().search(&query, &kinds).map_err(err)
}

#[tauri::command]
pub fn draft(state: S<'_>, chat_id: String) -> R<Option<Draft>> {
    state.store().draft(&chat_id).map_err(err)
}

#[tauri::command]
pub fn set_draft(state: S<'_>, chat_id: String, draft: Draft) -> R<()> {
    state.store().set_draft(&chat_id, &draft).map_err(err)
}

/// Personal bookmarks of text messages. Only this Mac sees them; LINE has none.
/// Omit `chat_id` for every bookmark, newest first.
#[tauri::command]
pub fn bookmarks(state: S<'_>, chat_id: Option<String>) -> R<Vec<Bookmark>> {
    state
        .store()
        .bookmarks(chat_id.as_deref())
        .map_err(err)
}

#[tauri::command]
pub fn set_bookmark(
    state: S<'_>,
    chat_id: String,
    message_id: String,
    text: String,
    bookmarked: bool,
) -> R<bool> {
    let on = state
        .store()
        .set_bookmark(&chat_id, &message_id, &text, bookmarked)
        .map_err(err)?;
    state.bookmarks_changed();
    Ok(on)
}

/// The raw LINE message, for the developer inspector.
#[tauri::command]
pub async fn raw_message(state: S<'_>, chat_id: String, message_id: String) -> R<String> {
    let s = state.inner().clone();
    if s.demo {
        return Err("ไม่มีข้อมูลจาก LINE ในโหมด demo".into());
    }
    line::raw_message(&s, &chat_id, &message_id)
        .await
        .map_err(|e| {
            if e.to_string() == "not_in_recent_100" {
                "ไม่พบในข้อความล่าสุด 100 ข้อความของแชทนี้".into()
            } else {
                format!("โหลดไม่สำเร็จ: {e}")
            }
        })
}

/// The URL `sendPostback` carries: `data` as it is when it already is a
/// `linepostback://` URL (a rich-menu area's), else a postback action's
/// data with its display text and legacy `text`.
pub fn postback_url(data: &str, display_text: Option<&str>, text: Option<&str>) -> String {
    use line_rs::client::postback::{Postback, is_postback_url};
    if is_postback_url(data) {
        return data.to_string();
    }
    let mut p = Postback::new(data);
    p.display_text = display_text.map(str::to_string);
    p.text = text.map(str::to_string);
    p.url()
}

/// Answer a bot's postback button: a flex message's (with `message_id`) or
/// a rich menu's (without). LINE's server, not the app, posts the
/// button's display text in the chat; it arrives like any other message.
#[tauri::command]
pub async fn send_postback(
    state: S<'_>,
    chat_id: String,
    message_id: Option<String>,
    data: String,
    display_text: Option<String>,
    text: Option<String>,
) -> R<()> {
    let url = postback_url(&data, display_text.as_deref(), text.as_deref());
    post_back(&state, &chat_id, message_id, &url).await
}

/// A flex or template "message" button. The text isn't sent as a message:
/// `linepostback://postback?_text=…` goes to `sendPostback`, in any chat,
/// and LINE's server posts the text as the user's message.
#[tauri::command]
pub async fn send_message_button(state: S<'_>, chat_id: String, message_id: Option<String>, text: String) -> R<()> {
    let url = line_rs::client::postback::message_url(&text);
    post_back(&state, &chat_id, message_id, &url).await
}

/// A flex or template datetime picker action, as the message has it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickerAction {
    #[serde(default)]
    data: String,
    #[serde(default)]
    mode: String,
    initial: Option<String>,
    max: Option<String>,
    min: Option<String>,
}

impl PickerAction {
    fn picker(&self) -> Option<line_rs::client::postback::DateTimePicker> {
        use line_rs::client::postback::{DateTimeMode, DateTimePicker};
        Some(DateTimePicker {
            data: self.data.clone(),
            mode: DateTimeMode::parse(&self.mode)?,
            initial: self.initial.clone(),
            max: self.max.clone(),
            min: self.min.clone(),
        })
    }
}

/// How to show a datetime picker: whether LINE would (`show`), the value
/// it starts on, and its bounds, all in the mode's format.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PickerStart {
    show: bool,
    start: String,
    min: Option<String>,
    max: Option<String>,
}

/// `now` is the current local time in the action's mode's format.
#[tauri::command]
pub fn datetime_picker(action: PickerAction, now: String) -> R<PickerStart> {
    let p = action.picker().ok_or("ปุ่มเลือกวันเวลานี้ใช้ไม่ได้")?;
    let read = |v: &Option<String>| v.as_deref().and_then(|v| p.mode.read(v));
    Ok(PickerStart {
        show: p.shows_picker(),
        start: p.starting_value(&now),
        min: read(&p.min),
        max: read(&p.max),
    })
}

/// Send what was picked (`value`), or, for an action LINE shows no picker
/// for, the action itself.
#[tauri::command]
pub async fn send_datetime_postback(
    state: S<'_>,
    chat_id: String,
    message_id: Option<String>,
    action: PickerAction,
    value: Option<String>,
) -> R<()> {
    let p = action.picker().ok_or("ปุ่มเลือกวันเวลานี้ใช้ไม่ได้")?;
    let url = match value {
        Some(v) => p.result_url(&p.mode.read(&v).ok_or("วันเวลาที่เลือกไม่ถูกต้อง")?),
        None => p.action_url(),
    };
    post_back(&state, &chat_id, message_id, &url).await
}

/// `sendPostback` with `url`, from the bot that sent message `message_id`
/// (none for a rich-menu area).
async fn post_back(state: &S<'_>, chat_id: &str, message_id: Option<String>, url: &str) -> R<()> {
    let s = state.inner().clone();
    if s.demo {
        return Err("ต้องเข้าสู่ระบบ LINE ก่อน".into());
    }
    let l = s.line().await.ok_or("not_logged_in")?;
    let message_id = message_id.filter(|m| !m.is_empty());
    // The flex message's sender is the bot the postback goes to.
    let from = message_id.as_deref().map(|id| {
        let msg = l.talk_message(id);
        msg.raw["from"]
            .as_str()
            .or(msg.raw["_from"].as_str())
            .unwrap_or(chat_id)
            .to_string()
    });
    l.client
        .base
        .talk()
        .send_postback_url(url, chat_id, message_id.as_deref(), from.as_deref())
        .await
        .map_err(|e| format!("ส่งคำตอบให้บอทไม่สำเร็จ: {e}"))?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiffOpen {
    url: String,
    chat_id: Option<String>,
    consent: Option<bool>,
    web: Option<bool>,
}

/// Open a LIFF link. Errors with `liff_consent_required` until the user agrees.
#[tauri::command]
pub async fn open_liff(state: S<'_>, req: LiffOpen) -> R<()> {
    crate::usage::hit(crate::usage::Action::OpenedLiff);
    let s = state.inner().clone();
    let link = crate::liff::parse_link(&req.url).ok_or("invalid_liff_id")?;
    let view = if s.demo || req.web.unwrap_or(false) {
        crate::liff::LiffView {
            liff_id: link.id.clone(),
            url: link.web_url(),
            mode: "web".into(),
            reason: Some(if s.demo {
                "โหมด demo".into()
            } else {
                "ไม่ได้อนุญาตสิทธิ์".into()
            }),
            info: serde_json::json!({ "requestedUrl": req.url }),
        }
    } else {
        crate::liff::issue(
            &s,
            &req.url,
            req.chat_id.clone(),
            req.consent.unwrap_or(false),
        )
        .await
        .map_err(err)?
    };
    if let Some(reason) = &view.reason {
        s.status(format!("เปิดเป็นหน้าเว็บ: {reason}"));
    }
    crate::liff::open_window(&s, &view, req.chat_id).map(|_| ()).map_err(err)
}

/// What LINE's consent page for a LIFF link asks for, to show before the
/// user agrees.
#[tauri::command]
pub async fn liff_consent_info(
    state: S<'_>,
    url: String,
    chat_id: Option<String>,
) -> R<crate::liff::ConsentInfo> {
    let s = state.inner().clone();
    crate::liff::consent_info(&s, &url, chat_id).await.map_err(err)
}

/// Every LIFF window opened this run, with its log.
#[tauri::command]
pub fn liff_dev_sessions() -> Vec<crate::liff_devtools::Session> {
    crate::liff_devtools::sessions()
}

/// Run JavaScript in a LIFF window; the result goes to its log.
#[tauri::command]
pub fn liff_dev_eval(app: tauri::AppHandle, label: String, code: String) -> R<()> {
    crate::liff_devtools::eval(&app, &label, &code).map_err(err)
}

#[tauri::command]
pub async fn open_liff_devtools(app: tauri::AppHandle, focus: Option<String>) -> R<()> {
    crate::liff_devtools::open(&app, focus.as_deref()).map_err(err)
}

/// `reload`, `inspect`, `close`, `reopen` (fresh tokens) or `web` (as a
/// plain page) for the LIFF window `label`.
#[tauri::command]
pub async fn liff_dev_action(state: S<'_>, label: String, action: String) -> R<()> {
    let s = state.inner().clone();
    let session = crate::liff_devtools::session(&label).ok_or("ไม่พบหน้าต่าง LIFF นี้")?;
    let requested = session.info["requestedUrl"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let window = || {
        s.app
            .get_webview_window(&label)
            .ok_or_else(|| "หน้าต่างนี้ปิดไปแล้ว".to_string())
    };
    match action.as_str() {
        "reload" => window()?.eval("location.reload()").map_err(err),
        "close" => window()?.close().map_err(err),
        "inspect" => {
            #[cfg(debug_assertions)]
            {
                window()?.open_devtools();
                Ok(())
            }
            #[cfg(not(debug_assertions))]
            {
                window()?;
                Err("Web Inspector เปิดได้เฉพาะ dev build".into())
            }
        }
        "reopen" => {
            crate::liff::open_external_or_liff(&s, &requested, session.chat_id);
            Ok(())
        }
        "web" => {
            let link = crate::liff::parse_link(&requested).ok_or("invalid_liff_id")?;
            let view = crate::liff::LiffView {
                liff_id: link.id.clone(),
                url: link.web_url(),
                mode: "web".into(),
                reason: Some("เปิดจาก LIFF DevTools".into()),
                info: serde_json::json!({ "requestedUrl": requested }),
            };
            crate::liff::open_window(&s, &view, session.chat_id).map(|_| ()).map_err(err)
        }
        _ => Err(format!("unknown action {action}")),
    }
}

#[tauri::command]
pub async fn liff_share(
    state: S<'_>,
    window: String,
    liff_id: String,
    ott: String,
    chat_ids: Vec<String>,
    messages: serde_json::Value,
) -> R<crate::liff::ShareResult> {
    let s = state.inner().clone();
    let result = if chat_ids.is_empty() {
        crate::liff::ShareResult {
            sent: 0,
            failed: vec![],
        }
    } else {
        crate::liff::share(&s, &liff_id, &chat_ids, &messages)
            .await
            .map_err(err)?
    };
    let outcome = crate::liff::picker_outcome(chat_ids.len(), &result);
    if let Err(e) = crate::liff::picker_result(&s, &liff_id, &ott, outcome).await {
        tracing::warn!("share picker result: {e}");
    }
    if let Some(w) = s.app.get_webview_window(&window) {
        let _ = w.set_focus();
    }
    Ok(result)
}

/// Open a chat in its own window.
#[tauri::command]
pub async fn open_chat_window(app: tauri::AppHandle, chat_id: String, title: String) -> R<()> {
    let label = format!("chat-{}", crate::media::safe_name(&chat_id));
    if let Some(w) = app.get_webview_window(&label) {
        return w.set_focus().map_err(err);
    }
    WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("index.html#/window/{chat_id}").into()),
    )
    .title(title)
    .inner_size(460.0, 760.0)
    .min_inner_size(420.0, 420.0)
    .overlay_title()
    .build()
    .map_err(err)?;
    Ok(())
}

#[tauri::command]
pub fn is_demo(state: S<'_>) -> bool {
    state.demo
}

/// "อยากได้ฟีเจอร์นี้": counted only with statistics on, like every event.
#[tauri::command]
pub fn want_feature(state: S<'_>, feature: String) -> R<()> {
    let f = crate::analytics::Feature::parse(&feature).ok_or_else(|| format!("unknown feature {feature}"))?;
    crate::analytics::send(&state, crate::analytics::Event::FeatureWanted(f));
    Ok(())
}

#[tauri::command]
pub fn analytics_status(state: S<'_>) -> crate::analytics::Status {
    crate::analytics::status(&state)
}

#[tauri::command]
pub fn set_analytics(state: S<'_>, on: bool) -> R<()> {
    crate::analytics::set(&state, on).map_err(err)
}

/// The problem report as it would be sent, for the user to read and edit.
#[tauri::command]
pub fn report_preview(state: S<'_>, req: crate::report::Request) -> String {
    crate::report::preview(&state, &req)
}

#[tauri::command]
pub fn send_report(state: S<'_>, report: String) -> R<()> {
    crate::analytics::send_report(&state, report).map_err(err)
}

/// An uncaught webview error. Only `name` and the frames of `stack` that
/// point into LAAB's scripts are kept; see `crash::from_js`.
#[tauri::command]
pub fn report_js_error(state: S<'_>, name: String, stack: String) {
    tracing::warn!("uncaught {name}: {stack}");
    crate::analytics::send(
        &state,
        crate::analytics::Event::Exception(crate::crash::from_js(&name, &stack)),
    );
}

/// A command the UI called failed. Logged here because most commands hand
/// their error to the UI and nothing else.
#[tauri::command]
pub fn log_error(command: String, error: String) {
    let error: String = error.chars().take(500).collect();
    tracing::warn!("{command} failed: {error}");
}

fn inside_data(state: &AppState, path: &str) -> R<std::path::PathBuf> {
    let p = std::path::PathBuf::from(path);
    if p.starts_with(&state.paths.root) && p.exists() {
        Ok(p)
    } else {
        Err("ไม่พบไฟล์".into())
    }
}

/// Open a downloaded attachment with its default app. An encrypted cache
/// file opens as a plain temp copy, deleted when LAAB quits.
#[tauri::command]
pub fn open_path(state: S<'_>, path: String) -> R<()> {
    let p = inside_data(&state, &path)?;
    let plain = crate::cache::plain_copy(&p).map_err(err)?;
    tauri_plugin_opener::open_path(plain, None::<&str>).map_err(err)
}

/// Show an attachment in Finder. An encrypted cache file means nothing in
/// Finder, so a plain copy is saved to Downloads and shown there.
#[tauri::command]
pub fn reveal_path(state: S<'_>, path: String) -> R<()> {
    let p = inside_data(&state, &path)?;
    let shown = if crate::vault::is_encrypted(&p) {
        crate::cache::export_to_downloads(&p).map_err(err)?
    } else {
        p
    };
    tauri_plugin_opener::reveal_item_in_dir(shown).map_err(err)
}

/// Bytes used by the cache.
#[tauri::command]
pub fn cache_size(state: S<'_>) -> u64 {
    crate::cache::usage(&state)
}

#[tauri::command]
pub fn clear_cache(state: S<'_>) -> R<()> {
    crate::cache::clear(&state).map_err(err)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Announcement {
    seq: String,
    text: String,
    link: Option<String>,
    creator: Option<String>,
    created_time: f64,
}

/// Pinned announcements shown as a banner over the chat, newest first.
/// Groups and rooms only: 1:1 / OA / Keep Memo leave this empty without a request.
#[tauri::command]
pub async fn announcements(state: S<'_>, chat_id: String) -> R<Vec<Announcement>> {
    let s = state.inner().clone();
    if s.demo {
        return Ok(if chat_id == "c_harvest" {
            vec![Announcement {
                seq: "1".into(),
                text: "เดโมให้ลูกค้าพรุ่งนี้ 14:00 ห้องประชุมใหญ่".into(),
                link: None,
                creator: Some("me".into()),
                created_time: now_ms(),
            }]
        } else {
            vec![]
        });
    }
    if chat_id.starts_with('u') {
        return Ok(vec![]);
    }
    let Some(l) = s.line().await else {
        return Ok(vec![]);
    };
    let list = l.chat(&chat_id).announcements().await.map_err(|e| {
        tracing::warn!("announcements {chat_id}: {e:?}");
        err(e)
    })?;
    let mut out: Vec<Announcement> = list
        .iter()
        .map(|v| v.to_json())
        .filter_map(|j| {
            Some(Announcement {
                seq: convert::str_of(&j["announcementSeq"])?,
                text: j["contents"]["text"].as_str().unwrap_or("").to_string(),
                link: convert::str_of(&j["contents"]["link"]),
                creator: convert::str_of(&j["creatorMid"]),
                created_time: convert::num_of(&j["createdTime"]).unwrap_or(0.0),
            })
        })
        .collect();
    out.sort_by(|a, b| b.created_time.total_cmp(&a.created_time));
    Ok(out)
}

/// The rich menu of an official account, or `None` if it has none.
#[tauri::command]
pub async fn rich_menu(state: S<'_>, chat_id: String) -> R<Option<crate::richmenu::RichMenu>> {
    let s = state.inner().clone();
    if s.demo {
        return Ok((chat_id == "b_parcel").then(crate::richmenu::demo));
    }
    let Some(l) = s.line().await else {
        return Ok(None);
    };
    let buddy = l.client.base.buddy();
    // The menu can differ per user; the personal detail names ours.
    let detail = buddy
        .get_buddy_detail_with_personal(
            line_rs::tv!({ "buddyMid": chat_id.clone(), "attributeSet": [0] }),
        )
        .await
        .map_err(|e| {
            tracing::warn!("buddy detail {chat_id}: {e:?}");
            err(e)
        })?
        .to_json();
    let Some(menu_id) = detail["personalDetail"]["richMenuId"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let bar = buddy
        .call(
            "getBuddyChatBarV2",
            line_rs::tv!({ "request": { "buddyMid": chat_id.clone(), "chatBarRevision": 0, "richMenuId": menu_id } }),
        )
        .await
        .map_err(|e| {
            tracing::warn!("chat bar {chat_id}: {e:?}");
            err(e)
        })?;
    Ok(crate::richmenu::from_chat_bar(&bar.to_json()))
}

/// An official account's badge: `premium` (green), `verified` (blue) or
/// `unverified` (gray), from `BuddyDetail.verifiedIconType` (field 41;
/// 1 = verified, 2 = premium). That field sits past the end of line-rs's
/// schema, so it may come back keyed by its id.
fn badge_of(detail: &serde_json::Value) -> &'static str {
    let icon = [&detail["verifiedIconType"], &detail["41"]]
        .into_iter()
        .find_map(convert::num_of);
    match icon {
        Some(1.0) => "verified",
        Some(2.0) => "premium",
        _ => "unverified",
    }
}

#[tauri::command]
pub async fn official_badge(state: S<'_>, chat_id: String) -> R<Option<&'static str>> {
    let s = state.inner().clone();
    if s.demo {
        return Ok(match chat_id.as_str() {
            "b_news" => Some("premium"),
            "b_parcel" => Some("verified"),
            _ => None,
        });
    }
    let Some(l) = s.line().await else {
        return Ok(None);
    };
    let detail = l
        .client
        .base
        .buddy()
        .get_buddy_detail(line_rs::tv!({ "buddyMid": chat_id.clone() }))
        .await
        .map_err(|e| {
            tracing::warn!("buddy detail {chat_id}: {e:?}");
            err(e)
        })?
        .to_json();
    Ok(Some(badge_of(&detail)))
}

// ---------------------------------------------------------------- line-rs extras

macro_rules! live {
    ($state:expr) => {{
        let s = $state.inner().clone();
        if s.demo {
            return Err("ต้องเข้าสู่ระบบ LINE ก่อน".into());
        }
        s
    }};
}

#[tauri::command]
pub async fn login_password(state: S<'_>, identifier: String, password: String) -> R<()> {
    let s = state.inner().clone();
    tokio::spawn(async move {
        let _ = line::login_password(s, identifier, password).await;
    });
    Ok(())
}

#[tauri::command]
pub async fn unsend(state: S<'_>, message_id: String) -> R<()> {
    let s = state.inner().clone();
    if s.demo {
        line::apply_unsend(&s, &message_id);
        return Ok(());
    }
    crate::actions::unsend(&s, &message_id)
        .await
        .map_err(|e| format!("ยกเลิกข้อความไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn edit_message(
    state: S<'_>,
    chat_id: String,
    message_id: String,
    text: String,
    mentions: Option<Vec<MentionSpan>>,
) -> R<()> {
    let s = live!(state);
    crate::actions::edit(&s, &chat_id, &message_id, &text, &mentions.unwrap_or_default())
        .await
        .map_err(|e| format!("แก้ไขข้อความไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn translate(state: S<'_>, text: String, target: String) -> R<String> {
    crate::usage::hit(crate::usage::Action::Translated);
    let s = live!(state);
    crate::actions::translate(&s, &text, &target)
        .await
        .map_err(|e| format!("แปลไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn save_to_keep(state: S<'_>, chat_id: String, message_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::save_to_keep(&s, &chat_id, &message_id)
        .await
        .map_err(|e| format!("บันทึกลง Keep ไม่สำเร็จ: {e}"))
}

/// A chat a forward or a shared contact couldn't reach, and why.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SendFailure {
    pub chat_id: String,
    pub error: String,
}

fn failures(failed: Vec<(String, String)>) -> Vec<SendFailure> {
    failed.into_iter().map(|(chat_id, error)| SendFailure { chat_id, error }).collect()
}

/// Forward a message to other chats; returns the ones that failed.
#[tauri::command]
pub async fn forward_message(state: S<'_>, chat_id: String, message_id: String, to: Vec<String>) -> R<Vec<SendFailure>> {
    let s = live!(state);
    Ok(failures(crate::actions::forward(&s, &chat_id, &message_id, &to).await))
}

/// Share someone's contact card with chats; returns the ones that failed.
#[tauri::command]
pub async fn share_contact(state: S<'_>, mid: String, name: Option<String>, to: Vec<String>) -> R<Vec<SendFailure>> {
    let s = live!(state);
    let name = name
        .filter(|n| !n.trim().is_empty())
        .or_else(|| s.store().chat(&mid).ok().flatten().map(|c| c.name))
        .unwrap_or_default();
    Ok(failures(crate::actions::share_contact(&s, &mid, &name, &to).await))
}

#[tauri::command]
pub async fn hide_chat(state: S<'_>, chat_id: String) -> R<()> {
    let s = state.inner().clone();
    if s.demo {
        s.store().hide_chat(&chat_id).map_err(err)?;
        s.chats_changed();
        return Ok(());
    }
    crate::actions::hide_chat(&s, &chat_id)
        .await
        .map_err(|e| format!("ซ่อนแชทไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn delete_history(state: S<'_>, chat_id: String) -> R<()> {
    let s = state.inner().clone();
    if s.demo {
        s.store().delete_history(&chat_id).map_err(err)?;
        s.messages_changed(&chat_id);
        s.chats_changed();
        return Ok(());
    }
    crate::actions::delete_history(&s, &chat_id)
        .await
        .map_err(|e| format!("ลบประวัติแชทไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn remove_announcement(state: S<'_>, chat_id: String, seq: i64) -> R<()> {
    let s = live!(state);
    crate::actions::remove_announcement(&s, &chat_id, seq)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn announce(state: S<'_>, chat_id: String, message_id: String, text: String) -> R<()> {
    let s = live!(state);
    crate::actions::announce(&s, &chat_id, &message_id, &text)
        .await
        .map_err(|e| format!("ตั้งประกาศไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn set_blocked(state: S<'_>, mid: String, blocked: bool) -> R<()> {
    let s = live!(state);
    crate::actions::set_blocked(&s, &mid, blocked)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn find_contact(state: S<'_>, query: String) -> R<crate::actions::FoundContact> {
    let s = live!(state);
    crate::actions::find_contact(&s, &query).await.map_err(err)
}

#[tauri::command]
pub async fn contact_profile(state: S<'_>, mid: String) -> R<crate::actions::ContactProfile> {
    let s = live!(state);
    crate::actions::contact_profile(&s, &mid).await.map_err(err)
}

#[tauri::command]
pub async fn add_friend(state: S<'_>, mid: String, via: crate::actions::FoundVia) -> R<()> {
    let s = live!(state);
    crate::actions::add_friend(&s, &mid, via)
        .await
        .map_err(|e| format!("เพิ่มเพื่อนไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn join_group_link(state: S<'_>, url: String) -> R<String> {
    let s = live!(state);
    crate::actions::join_group_link(&s, &url).await.map_err(err)
}

#[tauri::command]
pub async fn list_notes(state: S<'_>, chat_id: String) -> R<Vec<crate::actions::NotePost>> {
    let s = live!(state);
    crate::actions::list_notes(&s, &chat_id).await.map_err(err)
}

#[tauri::command]
pub async fn create_note(
    state: S<'_>,
    chat_id: String,
    text: String,
    photos: Option<Vec<String>>,
) -> R<()> {
    let s = live!(state);
    crate::actions::create_note(&s, &chat_id, &text, &photos.unwrap_or_default())
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn delete_note(state: S<'_>, chat_id: String, post_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::delete_note(&s, &chat_id, &post_id)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn calendar_events(
    state: S<'_>,
    chat_id: String,
) -> R<Vec<crate::actions::CalendarEvent>> {
    crate::usage::hit(crate::usage::Action::OpenedCalendar);
    if state.demo {
        return Ok(crate::demo::calendar_events(&chat_id));
    }
    let s = state.inner().clone();
    crate::actions::mark_calendar_used(&s);
    crate::actions::calendar_events(&s, &chat_id)
        .await
        .map_err(err)
}

/// The events a calendar window (a chat id, or `all`) last loaded, to show
/// while it loads fresh ones.
#[tauri::command]
pub fn cached_calendar(state: S<'_>, chat_id: String) -> Option<crate::actions::AllCalendars> {
    crate::actions::cached_calendar(state.inner(), &chat_id)
}

/// Every calendar's events, for the rail's ปฏิทิน window.
#[tauri::command]
pub async fn all_calendar_events(state: S<'_>) -> R<crate::actions::AllCalendars> {
    crate::usage::hit(crate::usage::Action::OpenedCalendar);
    if state.demo {
        return Ok(crate::demo::all_calendar_events());
    }
    let s = state.inner().clone();
    crate::actions::mark_calendar_used(&s);
    crate::actions::all_calendar_events(&s).await.map_err(err)
}

#[tauri::command]
pub async fn create_calendar_event(
    state: S<'_>,
    chat_id: String,
    event: crate::actions::CalendarEventInput,
    notify: bool,
) -> R<()> {
    if state.demo {
        crate::demo::save_calendar_event(&chat_id, None, &event);
        return Ok(());
    }
    let s = state.inner().clone();
    crate::actions::create_calendar_event(&s, &chat_id, &event, notify)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn update_calendar_event(
    state: S<'_>,
    chat_id: String,
    event_id: String,
    updated_at: i64,
    event: crate::actions::CalendarEventInput,
    notify: bool,
) -> R<()> {
    if state.demo {
        crate::demo::save_calendar_event(&chat_id, Some(&event_id), &event);
        return Ok(());
    }
    let s = state.inner().clone();
    crate::actions::update_calendar_event(&s, &chat_id, &event_id, updated_at, &event, notify)
        .await
        .map_err(err)
}

/// Accept or decline an invitation to a calendar event.
#[tauri::command]
pub async fn respond_calendar_invitation(
    state: S<'_>,
    chat_id: String,
    event_id: String,
    recur_id: Option<i64>,
    accept: bool,
    updated_at: i64,
) -> R<()> {
    if state.demo {
        crate::demo::respond_calendar_invitation(&chat_id, &event_id, accept);
        return Ok(());
    }
    let s = state.inner().clone();
    crate::actions::respond_calendar_invitation(&s, &chat_id, &event_id, recur_id, accept, updated_at)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn delete_calendar_event(
    state: S<'_>,
    chat_id: String,
    event_id: String,
    updated_at: i64,
    notify: bool,
) -> R<()> {
    if state.demo {
        crate::demo::delete_calendar_event(&chat_id, &event_id);
        return Ok(());
    }
    let s = state.inner().clone();
    crate::actions::delete_calendar_event(&s, &chat_id, &event_id, updated_at, notify)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn list_albums(state: S<'_>, chat_id: String) -> R<Vec<crate::actions::Album>> {
    let s = live!(state);
    crate::actions::list_albums(&s, &chat_id).await.map_err(err)
}

#[tauri::command]
pub async fn album_photos(
    state: S<'_>,
    chat_id: String,
    album_id: String,
    limit: Option<u32>,
) -> R<Vec<crate::actions::AlbumPhoto>> {
    let s = live!(state);
    crate::actions::album_photos(&s, &chat_id, &album_id, limit.unwrap_or(1000))
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn create_album(state: S<'_>, chat_id: String, title: String) -> R<()> {
    let s = live!(state);
    crate::actions::create_album(&s, &chat_id, &title)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn rename_album(state: S<'_>, chat_id: String, album_id: String, title: String) -> R<()> {
    let s = live!(state);
    crate::actions::rename_album(&s, &chat_id, &album_id, &title)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn delete_album(state: S<'_>, chat_id: String, album_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::delete_album(&s, &chat_id, &album_id)
        .await
        .map_err(err)
}

/// Delete a message from this device only, as LINE's "ลบ" does.
#[tauri::command]
pub fn delete_message(state: S<'_>, message_id: String) -> R<()> {
    let chat = state.store().delete_message(&message_id).map_err(err)?;
    if let Some(chat) = chat {
        line::refresh_preview(&state, &chat);
        state.messages_changed(&chat);
        state.bookmarks_changed();
    }
    Ok(())
}

#[tauri::command]
pub async fn leave_group(state: S<'_>, chat_id: String) -> R<()> {
    let s = live!(state);
    let l = s.line().await.ok_or("not_logged_in")?;
    l.chat(&chat_id)
        .leave()
        .await
        .map_err(|e| format!("ออกจากกลุ่มไม่สำเร็จ: {e}"))?;
    s.store().hide_chat(&chat_id).map_err(err)?;
    s.chats_changed();
    Ok(())
}

#[tauri::command]
pub async fn accept_message_request(state: S<'_>, chat_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::accept_message_request(&s, &chat_id)
        .await
        .map_err(|e| format!("ยอมรับข้อความไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn delete_message_request(state: S<'_>, chat_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::delete_message_request(&s, &chat_id)
        .await
        .map_err(|e| format!("ลบคำขอข้อความไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn accept_invitation(state: S<'_>, chat_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::accept_invitation(&s, &chat_id)
        .await
        .map_err(|e| format!("เข้ากลุ่มไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn reject_invitation(state: S<'_>, chat_id: String) -> R<()> {
    let s = live!(state);
    crate::actions::reject_invitation(&s, &chat_id)
        .await
        .map_err(|e| format!("ปฏิเสธคำเชิญไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn create_group(state: S<'_>, name: String, mids: Vec<String>) -> R<String> {
    let s = live!(state);
    crate::actions::create_group(&s, &name, &mids)
        .await
        .map_err(|e| format!("สร้างกลุ่มไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn invite_members(state: S<'_>, chat_id: String, mids: Vec<String>) -> R<()> {
    let s = live!(state);
    crate::actions::invite_members(&s, &chat_id, &mids)
        .await
        .map_err(|e| format!("เชิญไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn remove_member(state: S<'_>, chat_id: String, mid: String) -> R<()> {
    let s = live!(state);
    crate::actions::remove_member(&s, &chat_id, &mid)
        .await
        .map_err(|e| format!("ลบสมาชิกไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn cancel_invitation(state: S<'_>, chat_id: String, mids: Vec<String>) -> R<()> {
    let s = live!(state);
    crate::actions::cancel_invitation(&s, &chat_id, &mids)
        .await
        .map_err(|e| format!("ยกเลิกคำเชิญไม่สำเร็จ: {e}"))
}

#[tauri::command]
pub async fn rename_group(state: S<'_>, chat_id: String, name: String) -> R<()> {
    let s = live!(state);
    crate::actions::rename_group(&s, &chat_id, &name)
        .await
        .map_err(|e| format!("เปลี่ยนชื่อกลุ่มไม่สำเร็จ: {e}"))
}

/// People invited to a group who have not joined yet (load `members`
/// first).
#[tauri::command]
pub fn invitees(state: S<'_>, chat_id: String) -> R<Vec<ChatMember>> {
    state.store().invitees(&chat_id).map_err(err)
}

/// Photos & videos (`media`), files (`files`) or links (`links`) of a chat.
#[tauri::command]
pub fn chat_media(state: S<'_>, chat_id: String, kind: String) -> R<Vec<Message>> {
    state.store().chat_media(&chat_id, &kind).map_err(err)
}

/// Write text the user chose to save (บันทึกแชท) to the path they picked.
#[tauri::command]
pub fn save_text(path: String, text: String) -> R<()> {
    std::fs::write(&path, text).map_err(err)
}

/// Save an attachment: to Downloads (`dest` empty) or to the chosen path.
#[tauri::command]
pub async fn save_attachment(
    state: S<'_>,
    chat_id: String,
    message_id: String,
    dest: Option<String>,
) -> R<String> {
    let s = state.inner().clone();
    let (m, src) = attachment(&s, &chat_id, &message_id).await?;
    let target = match dest.filter(|d| !d.is_empty()) {
        Some(d) => std::path::PathBuf::from(d),
        None => {
            let name = crate::media::save_name(m.file_name.as_deref(), &message_id, &src);
            dirs::download_dir()
                .ok_or("ไม่พบโฟลเดอร์ดาวน์โหลด")?
                .join(name)
        }
    };
    crate::vault::export(&src, &target).map_err(err)?;
    Ok(target.to_string_lossy().into_owned())
}

/// A message's attachment in the cache, downloaded if it isn't there yet.
async fn attachment(s: &Arc<AppState>, chat_id: &str, message_id: &str) -> R<(Message, std::path::PathBuf)> {
    let m = s
        .store()
        .message(message_id)
        .map_err(err)?
        .ok_or("ไม่พบข้อความ")?;
    let src = match m
        .file_path
        .clone()
        .or(m.image_path.clone())
        .filter(|p| std::path::Path::new(p).exists())
    {
        Some(p) => std::path::PathBuf::from(p),
        None if s.demo => return Err("ไม่มีไฟล์ในโหมด demo".into()),
        None => crate::media::download_file(s, chat_id, message_id, m.file_name.clone())
            .await
            .map_err(err)?,
    };
    Ok((m, src))
}

/// The name to offer when saving an attachment: its own name, else
/// `LINE_<id>` with the extension of what the file really is (a GIF, PNG,
/// video...), not always `.jpg`.
#[tauri::command]
pub async fn attachment_name(state: S<'_>, chat_id: String, message_id: String) -> R<String> {
    let s = state.inner().clone();
    let (m, src) = attachment(&s, &chat_id, &message_id).await?;
    Ok(crate::media::save_name(m.file_name.as_deref(), &message_id, &src))
}

/// Open a small LAAB window, like LINE's separate albums/notes and media windows.
/// The hash route of an albums/notes or media window. The tab, and the note
/// "ดูโน้ต" asked for, travel in the query; `at` is a fresh stamp, so asking
/// again for the note already in the URL still reopens it.
fn aux_route(
    kind: &str,
    chat_id: &str,
    tab: Option<String>,
    post: Option<String>,
    at: u64,
) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in [("tab", tab), ("post", post)] {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            query.append_pair(k, &v);
        }
    }
    query.append_pair("at", &at.to_string());
    let chat: String = url::form_urlencoded::byte_serialize(chat_id.as_bytes()).collect();
    format!("/{kind}/{chat}?{}", query.finish())
}

/// Commands that open a window are async: a sync one runs on the main
/// thread, and on Windows WebView2 then deadlocks and the window stays
/// blank white.
#[tauri::command]
pub async fn open_aux_window(
    app: tauri::AppHandle,
    kind: String,
    chat_id: String,
    title: String,
    tab: Option<String>,
    post: Option<String>,
) -> R<()> {
    let label = format!(
        "aux-{}-{}",
        crate::media::safe_name(&kind),
        crate::media::safe_name(&chat_id)
    );
    let route = aux_route(&kind, &chat_id, tab, post, now_ms() as u64);
    if let Some(w) = app.get_webview_window(&label) {
        // Already open: move it to the asked-for tab or note.
        let hash = serde_json::to_string(&route).map_err(err)?;
        w.eval(format!("location.hash = {hash}")).map_err(err)?;
        let _ = w.unminimize();
        return w.set_focus().map_err(err);
    }
    let (w, h) = match kind.as_str() {
        "media" => (420.0, 640.0),
        "calendar" => (360.0, 643.0),
        _ => (327.0, 643.0),
    };
    WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("index.html#{route}").into()),
    )
    .title(title)
    .inner_size(w, h)
    .min_inner_size(300.0, 400.0)
    .overlay_title()
    .build()
    .map_err(err)?;
    Ok(())
}

/// The page of history before the oldest stored message; 0 at its start.
#[tauri::command]
pub async fn older_messages(state: S<'_>, chat_id: String) -> R<usize> {
    if state.demo {
        return Ok(0);
    }
    let s = state.inner().clone();
    line::fetch_older(&s, &chat_id).await.map_err(err)
}

/// Show photos and videos in LAAB's viewer window, opening it on first use.
#[tauri::command]
pub async fn open_viewer(app: tauri::AppHandle, state: S<'_>, payload: serde_json::Value) -> R<()> {
    use tauri::Emitter;
    *state.viewer.lock().unwrap_or_else(|e| e.into_inner()) = payload.clone();
    if let Some(w) = app.get_webview_window("viewer") {
        w.emit("viewer-show", payload).map_err(err)?;
        let _ = w.unminimize();
        return w.set_focus().map_err(err);
    }
    let w = WebviewWindowBuilder::new(&app, "viewer", WebviewUrl::App("index.html#/viewer".into()))
        // The page retitles it with the chat's name, as LINE does.
        .title("รูปภาพ")
        .inner_size(900.0, 760.0)
        .min_inner_size(480.0, 360.0);
    // On Windows a window's theme is its own, so the builder can do it.
    #[cfg(not(target_os = "macos"))]
    let w = w.theme(Some(tauri::Theme::Dark));
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    let w = w
        .build()
        .map_err(err)?;
    #[cfg(target_os = "macos")]
    dark_title_bar(&w);
    Ok(())
}

/// Give the viewer a dark title bar, to match its page. Not with the
/// builder's `theme`: on macOS that sets the whole app's appearance, and
/// the main window turned dark with it.
#[cfg(target_os = "macos")]
fn dark_title_bar(w: &tauri::WebviewWindow) {
    let window = w.clone();
    let _ = w.run_on_main_thread(move || {
        use objc2_app_kit::{NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSWindow};
        // Looked up here, so a window closed meanwhile is not touched.
        let Ok(ptr) = window.ns_window() else {
            return;
        };
        // SAFETY: the viewer's NSWindow, alive while `window` is held, used
        // on the main thread; the name is an AppKit constant.
        let (ns, name) = unsafe { (&*(ptr as *const NSWindow), NSAppearanceNameDarkAqua) };
        ns.setAppearance(NSAppearance::appearanceNamed(name).as_deref());
    });
}

/// The viewer's "›" next to the date: show that message in the main window.
#[tauri::command]
pub fn show_message(app: tauri::AppHandle, chat_id: String, message_id: String) {
    crate::show_in_main(&app, &chat_id, Some(&message_id));
}

#[tauri::command]
pub fn viewer_payload(state: S<'_>) -> serde_json::Value {
    state
        .viewer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[tauri::command]
pub fn quit(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub async fn note_detail(
    state: S<'_>,
    chat_id: String,
    post_id: String,
) -> R<crate::actions::NoteDetail> {
    let s = live!(state);
    crate::actions::note_detail(&s, &chat_id, &post_id)
        .await
        .map_err(err)
}

#[tauri::command]
pub async fn add_comment(
    state: S<'_>,
    chat_id: String,
    post_id: String,
    text: String,
    author_mid: Option<String>,
) -> R<()> {
    let s = live!(state);
    crate::actions::add_comment(&s, &chat_id, &post_id, &text, author_mid.as_deref())
        .await
        .map_err(|e| format!("แสดงความคิดเห็นไม่สำเร็จ: {e}"))
}

/// Returns an attachment's bytes for copying a photo to the clipboard.
#[tauri::command]
pub async fn message_bytes(state: S<'_>, chat_id: String, message_id: String) -> R<tauri::ipc::Response> {
    let path = download(state, chat_id, message_id, None).await?;
    let data = tokio::task::spawn_blocking(move || crate::vault::read(std::path::Path::new(&path)))
        .await
        .map_err(err)?
        .map_err(err)?;
    Ok(tauri::ipc::Response::new(data))
}

#[tauri::command]
pub fn mcp_settings() -> crate::mcp::Settings {
    crate::mcp::settings()
}

#[tauri::command]
pub fn set_mcp_settings(state: S<'_>, settings: crate::mcp::Settings) -> R<()> {
    crate::mcp::set_settings(&state, settings).map_err(err)
}

#[tauri::command]
pub fn mcp_activity() -> Vec<crate::mcp::Activity> {
    crate::mcp::activity()
}

#[tauri::command]
pub fn clear_mcp_activity(state: S<'_>) {
    crate::mcp::clear_activity(&state);
}

#[tauri::command]
pub fn mcp_setup(state: S<'_>) -> crate::mcp::Setup {
    crate::mcp::setup(&state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aux_route_carries_the_tab_and_note() {
        assert_eq!(
            aux_route(
                "albums",
                "c1",
                Some("notes".into()),
                Some("1179264411713515628".into()),
                5
            ),
            "/albums/c1?tab=notes&post=1179264411713515628&at=5"
        );
        assert_eq!(
            aux_route("media", "c1", None, Some(String::new()), 6),
            "/media/c1?at=6"
        );
    }

    #[test]
    fn datetime_pickers_start_inside_their_bounds() {
        let action = |initial: Option<&str>, min: Option<&str>| PickerAction {
            data: "d".into(),
            mode: "time".into(),
            initial: initial.map(str::to_string),
            max: Some("18:00".into()),
            min: min.map(str::to_string),
        };
        let start = datetime_picker(action(None, Some("10:00")), "08:15".into()).unwrap();
        assert_eq!(
            start,
            PickerStart { show: true, start: "10:00".into(), min: Some("10:00".into()), max: Some("18:00".into()) }
        );
        assert!(!datetime_picker(action(Some("19:00"), None), "08:15".into()).unwrap().show);
        let mut odd = action(None, None);
        odd.mode = "week".into();
        assert!(datetime_picker(odd, "08:15".into()).is_err());
    }

    #[test]
    fn postbacks_go_as_linepostback_urls() {
        assert_eq!(
            postback_url("a=1", Some("ซื้อ"), None),
            "linepostback://postback?_data=a%3D1&_displayText=%E0%B8%8B%E0%B8%B7%E0%B9%89%E0%B8%AD"
        );
        assert_eq!(postback_url("x", None, Some("")), "linepostback://postback?_data=x");
        // A rich-menu area's URL goes as it is.
        let menu = "linepostback://postback?_data=menu%3D1&_displayText=Hi";
        assert_eq!(postback_url(menu, Some("ignored"), None), menu);
    }

    #[test]
    fn files_go_as_the_media_their_extension_says() {
        assert_eq!(media_kind("jpg"), ObjType::Image);
        assert_eq!(media_kind("gif"), ObjType::Gif);
        assert_eq!(media_kind("mov"), ObjType::Video);
        assert_eq!(media_kind("m4a"), ObjType::Audio);
        assert_eq!(media_kind("mp3"), ObjType::Audio);
        assert_eq!(media_kind("pdf"), ObjType::File);
    }

    #[test]
    fn two_or_more_photos_go_as_one_group_where_the_first_was() {
        let paths = |names: &[&str]| names.iter().map(|n| format!("/tmp/{n}")).collect::<Vec<_>>();
        assert_eq!(
            send_plan(&paths(&["a.pdf", "b.JPG", "c.mov", "d.png", "e.gif", "f.heic"])),
            [SendStep::One(0), SendStep::Group(vec![1, 3, 5]), SendStep::One(2), SendStep::One(4)]
        );
        // One photo, or GIFs only, go one by one.
        assert_eq!(send_plan(&paths(&["a.jpg", "b.mov"])), [SendStep::One(0), SendStep::One(1)]);
        assert_eq!(send_plan(&paths(&["a.gif", "b.gif"])), [SendStep::One(0), SendStep::One(1)]);
        assert_eq!(send_plan(&[]), []);
    }

    #[test]
    fn reads_an_mp4_length() {
        fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        }
        // version 0: flags, created, modified, timescale 1000, duration 2500
        let mut mvhd = vec![0u8; 12];
        mvhd.extend_from_slice(&1000u32.to_be_bytes());
        mvhd.extend_from_slice(&2500u32.to_be_bytes());
        let mut file = mp4_box(b"ftyp", b"M4A ");
        file.extend(mp4_box(b"moov", &mp4_box(b"mvhd", &mvhd)));
        assert_eq!(mp4_duration_ms(&file), Some(2500));
        assert_eq!(mp4_duration_ms(b"not an mp4"), None);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn reads_an_audio_clips_length() {
        let ms = audio_duration_ms(std::path::Path::new("/System/Library/Sounds/Glass.aiff")).await;
        assert!(ms.is_some_and(|ms| ms > 500 && ms < 5000), "{ms:?}");
        assert_eq!(audio_duration_ms(std::path::Path::new("/nonexistent.m4a")).await, None);
    }
}

/// macOS: the page runs under the title bar, as in LINE for Mac. Other
/// systems keep their own title bar.
pub(crate) trait OverlayTitle {
    fn overlay_title(self) -> Self;
}

impl<'a, R: tauri::Runtime, M: tauri::Manager<R>> OverlayTitle for WebviewWindowBuilder<'a, R, M> {
    #[cfg(target_os = "macos")]
    fn overlay_title(self) -> Self {
        self.title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
    }

    #[cfg(not(target_os = "macos"))]
    fn overlay_title(self) -> Self {
        self
    }
}

/// Latest release of the Windows fork: its tag and page. The macOS updater
/// can't serve Windows builds, so the app only tells the user a newer one exists.
#[tauri::command]
pub async fn latest_windows_release() -> R<(String, String)> {
    let client = reqwest::Client::builder()
        .user_agent("LAAB-update-check")
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = client
        .get("https://api.github.com/repos/IAM9PASA/laab/releases/latest")
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let field = |k: &str| v[k].as_str().map(str::to_owned).ok_or_else(|| format!("no {k} in release"));
    Ok((field("tag_name")?, field("html_url")?))
}
