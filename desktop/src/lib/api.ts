import { invoke as tauriInvoke, type InvokeArgs, type InvokeOptions } from "@tauri-apps/api/core";
import { isWindows } from "./platform";
import { listen } from "@tauri-apps/api/event";
import { QueryClient, queryOptions, useQuery } from "@tanstack/react-query";
import { useEffect } from "react";
import { translateTarget } from "./translate";
import { setUi } from "./ui";
import type { ViewerPayload } from "./viewer";
import type {
  AllCalendars,
  CalendarEvent,
  CalendarEventInput,
  Album,
  AnalyticsStatus,
  Bookmark,
  McpActivity,
  McpSettings,
  McpSetup,
  AlbumPhoto,
  ChatList,
  ChatMember,
  ContactProfile,
  Draft,
  DroppedFile,
  FoundVia,
  Friend,
  LinkPreview,
  MentionSpan,
  Message,
  NoteDetail,
  OfficialBadge,
  PickerAction,
  PickerStart,
  NotePost,
  Person,
  LiffDevSession,
  ReactionName,
  RichMenu,
  SearchHit,
  SearchKind,
  Session,
  Sticker,
  StickerPack,
  Workspace,
} from "./types";

export const queryClient = new QueryClient({
  defaultOptions: { queries: { staleTime: Infinity, refetchOnWindowFocus: false, retry: false } },
});

/** Calls a command. A failure also goes to LAAB's log, so a problem report
 *  can show which command failed and why. */
function invoke<T>(command: string, args?: InvokeArgs, options?: InvokeOptions): Promise<T> {
  return tauriInvoke<T>(command, args, options).catch((e: unknown) => {
    tauriInvoke("log_error", { command, error: String(e) }).catch(() => {});
    throw e;
  });
}

/** Mark a send from this app, so the chat scrolls down to it. */
function sent<T>(p: Promise<T>): Promise<T> {
  setUi({ sentAt: Date.now() });
  return p;
}

export const api = {
  session: () => invoke<Session>("session"),
  loginQr: () => invoke<void>("login_qr"),
  logout: () => invoke<void>("logout"),
  chats: () => invoke<ChatList>("chats"),
  people: () => invoke<Record<string, Person>>("people"),
  friends: () => invoke<Friend[]>("friends"),
  messages: (chatId: string, limit: number) => invoke<Message[]>("messages", { chatId, limit }),
  /** Fetch the page of history before the oldest stored message; 0 at its start. */
  olderMessages: (chatId: string) => invoke<number>("older_messages", { chatId }),
  reads: (chatId: string) => invoke<Record<string, string>>("reads", { chatId }),
  members: (chatId: string, force = false) => invoke<ChatMember[]>("members", { chatId, force }),
  setFocus: (chatId: string | null, active: boolean) => invoke<void>("set_focus", { chatId, active }),
  openChat: (chatId: string) => invoke<{ unreadFrom: string | null; fromAnchor: boolean }>("open_chat", { chatId }),
  /** `keepUnreadFrom`: ack LINE unread but leave a Discord-style divider. */
  markRead: (chatId: string, keepUnreadFrom = false) => invoke<void>("mark_read", { chatId, keepUnreadFrom }),
  /** Chat-list mark when `messageId` is omitted; Discord-style from a message when set. */
  markUnread: (chatId: string, messageId?: string) => invoke<void>("mark_unread", { chatId, messageId: messageId ?? null }),
  refresh: (full = true) => invoke<void>("refresh", { full }),
  reloadChat: (chatId: string) => invoke<void>("reload_chat", { chatId }),
  /** A reqSeq for one message, sent again with each retry of it. */
  newReqSeq: () => invoke<number>("new_req_seq"),
  sendText: (
    chatId: string,
    text: string,
    mentions: MentionSpan[],
    replyTo: string | null = null,
    reqSeq: number | null = null,
    silent = false,
  ) => sent(invoke<Message>("send_text", { chatId, text, mentions, replyTo, reqSeq, silent })),
  /** `silent`: without a notification on the others' devices. */
  sendSticker: (chatId: string, sticker: Sticker, silent = false) => sent(invoke<void>("send_sticker", { chatId, sticker, silent })),
  sendEmoji: (chatId: string, emojiId: string) => sent(invoke<Message>("send_emoji", { chatId, emojiId })),
  /** The recent stickers and every owned package, without their stickers. */
  stickers: () => invoke<StickerPack[]>("stickers"),
  /** One package with all its stickers. */
  stickerPack: (id: string, name: string, version: string | null) => invoke<StickerPack>("sticker_pack", { id, name, version }),
  /** Sends each file, going on past failures; resolves to the ones that failed. */
  sendFiles: (chatId: string, paths: string[], silent = false) =>
    sent(invoke<{ path: string; error: string }[]>("send_files", { chatId, paths, silent })),
  /** Name, size and kind of files dragged onto a chat. */
  droppedFiles: (paths: string[]) => invoke<DroppedFile[]>("dropped_files", { paths }),
  sendImageBytes: (chatId: string, bytes: Uint8Array, fileName: string) =>
    sent(invoke<void>("send_image_bytes", bytes, { headers: { "chat-id": chatId, "file-name": encodeURIComponent(fileName) } })),
  messageBytes: (chatId: string, messageId: string) => invoke<ArrayBuffer>("message_bytes", { chatId, messageId }),
  download: (chatId: string, messageId: string, fileName: string | null) => invoke<string>("download", { chatId, messageId, fileName }),
  react: (chatId: string, messageId: string, reaction: ReactionName | null) => invoke<void>("react", { chatId, messageId, reaction }),
  setMuted: (chatId: string, muted: boolean) => invoke<void>("set_muted", { chatId, muted }),
  setPinned: (chatId: string, workspaceId: string, pinned: boolean) => invoke<void>("set_pinned", { chatId, workspaceId, pinned }),
  addWorkspace: (name: string) => invoke<Workspace>("add_workspace", { name }),
  createFolder: (name: string, chatIds: string[], from: string | null) => invoke<Workspace>("create_folder", { name, chatIds, from }),
  moveToFolder: (chatId: string, from: string | null, to: string | null) => invoke<void>("move_to_folder", { chatId, from, to }),
  renameFolder: (id: string, name: string) => invoke<void>("rename_folder", { id, name }),
  deleteFolder: (id: string) => invoke<void>("delete_folder", { id }),
  search: (query: string, kinds: SearchKind[]) => invoke<SearchHit[]>("search", { query, kinds }),
  draft: (chatId: string) => invoke<Draft | null>("draft", { chatId }),
  setDraft: (chatId: string, draft: Draft) => invoke<void>("set_draft", { chatId, draft }),
  /** Personal bookmarks. Omit `chatId` for every chat, newest first. */
  bookmarks: (chatId?: string | null) => invoke<Bookmark[]>("bookmarks", { chatId: chatId ?? null }),
  setBookmark: (chatId: string, messageId: string, text: string, bookmarked: boolean) =>
    invoke<boolean>("set_bookmark", { chatId, messageId, text, bookmarked }),
  rawMessage: (chatId: string, messageId: string) => invoke<string>("raw_message", { chatId, messageId }),
  /** A bot's postback button. `messageId` is null for rich-menu areas, whose `data` is the whole linepostback URL. */
  sendPostback: (chatId: string, messageId: string | null, data: string, displayText: string | null, text: string | null = null) =>
    invoke<void>("send_postback", { chatId, messageId, data, displayText, text }),
  /** A flex or template "message" button: LINE posts `text` for the user through the bot. */
  sendMessageButton: (chatId: string, messageId: string, text: string) =>
    sent(invoke<void>("send_message_button", { chatId, messageId, text })),
  /** Whether LINE shows a picker for a datetime picker button, and where it starts. `now` is in the mode's format. */
  datetimePicker: (action: PickerAction, now: string) => invoke<PickerStart>("datetime_picker", { action, now }),
  /** The value picked, or null to send the button's own postback. */
  sendDatetimePostback: (chatId: string, messageId: string, action: PickerAction, value: string | null) =>
    invoke<void>("send_datetime_postback", { chatId, messageId, action, value }),
  openLiff: (req: { url: string; chatId?: string | null; consent?: boolean; web?: boolean }) => invoke<void>("open_liff", { req }),
  liffDevSessions: () => invoke<LiffDevSession[]>("liff_dev_sessions"),
  liffDevAction: (label: string, action: "reload" | "inspect" | "close" | "reopen" | "web") =>
    invoke<void>("liff_dev_action", { label, action }),
  liffDevEval: (label: string, code: string) => invoke<void>("liff_dev_eval", { label, code }),
  openLiffDevtools: (focus: string | null = null) => invoke<void>("open_liff_devtools", { focus }),
  /** What LINE's consent page for a LIFF link asks for; grants nothing. */
  liffConsentInfo: (url: string, chatId: string | null) =>
    invoke<{ permissions: { code: string; label: string }[]; consentUrl: string }>("liff_consent_info", { url, chatId }),
  liffShare: (window: string, liffId: string, ott: string, chatIds: string[], messages: unknown) =>
    invoke<{ sent: number; failed: string[] }>("liff_share", { window, liffId, ott, chatIds, messages }),
  openChatWindow: (chatId: string, title: string) => invoke<void>("open_chat_window", { chatId, title }),
  isDemo: () => invoke<boolean>("is_demo"),
  analyticsStatus: () => invoke<AnalyticsStatus>("analytics_status"),
  setAnalytics: (on: boolean) => invoke<void>("set_analytics", { on }),
  reportPreview: (req: { messageId: string | null; content: boolean; log: boolean }) => invoke<string>("report_preview", { req }),
  sendReport: (report: string) => invoke<void>("send_report", { report }),
  reportJsError: (name: string, stack: string) => invoke<void>("report_js_error", { name, stack }),
  announcements: (chatId: string) =>
    invoke<{ seq: string; text: string; link: string | null; creator: string | null; createdTime: number }[]>("announcements", { chatId }),
  richMenu: (chatId: string) => invoke<RichMenu | null>("rich_menu", { chatId }),
  officialBadge: (chatId: string) => invoke<OfficialBadge | null>("official_badge", { chatId }),
  loginPassword: (identifier: string, password: string) => invoke<void>("login_password", { identifier, password }),
  unsend: (messageId: string) => invoke<void>("unsend", { messageId }),
  editMessage: (chatId: string, messageId: string, text: string, mentions: MentionSpan[] = []) =>
    invoke<void>("edit_message", { chatId, messageId, text, mentions }),
  translate: (text: string, target = translateTarget()) => invoke<string>("translate", { text, target }),
  saveToKeep: (chatId: string, messageId: string) => invoke<void>("save_to_keep", { chatId, messageId }),
  hideChat: (chatId: string) => invoke<void>("hide_chat", { chatId }),
  deleteHistory: (chatId: string) => invoke<void>("delete_history", { chatId }),
  removeAnnouncement: (chatId: string, seq: number) => invoke<void>("remove_announcement", { chatId, seq }),
  announce: (chatId: string, messageId: string, text: string) => invoke<void>("announce", { chatId, messageId, text }),
  setBlocked: (mid: string, blocked: boolean) => invoke<void>("set_blocked", { mid, blocked }),
  findContact: (query: string) =>
    invoke<{ mid: string; name: string; picture: string | null; via: FoundVia | null }>("find_contact", { query }),
  addFriend: (mid: string, via: FoundVia) => invoke<void>("add_friend", { mid, via }),
  contactProfile: (mid: string) => invoke<ContactProfile>("contact_profile", { mid }),
  joinGroupLink: (url: string) => invoke<string>("join_group_link", { url }),
  listNotes: (chatId: string) => invoke<NotePost[]>("list_notes", { chatId }),
  createNote: (chatId: string, text: string, photos: string[] = []) => invoke<void>("create_note", { chatId, text, photos }),
  noteDetail: (chatId: string, postId: string) => invoke<NoteDetail>("note_detail", { chatId, postId }),
  addComment: (chatId: string, postId: string, text: string, authorMid: string | null = null) =>
    invoke<void>("add_comment", { chatId, postId, text, authorMid }),
  deleteNote: (chatId: string, postId: string) => invoke<void>("delete_note", { chatId, postId }),
  calendarEvents: (chatId: string) => invoke<CalendarEvent[]>("calendar_events", { chatId }),
  allCalendarEvents: () => invoke<AllCalendars>("all_calendar_events"),
  /** What a calendar window (a chat id, or ALL_CALENDARS) last loaded. */
  cachedCalendar: (chatId: string) => invoke<AllCalendars | null>("cached_calendar", { chatId }),
  createCalendarEvent: (chatId: string, event: CalendarEventInput, notify: boolean) =>
    invoke<void>("create_calendar_event", { chatId, event, notify }),
  updateCalendarEvent: (chatId: string, eventId: string, updatedAt: number, event: CalendarEventInput, notify: boolean) =>
    invoke<void>("update_calendar_event", { chatId, eventId, updatedAt, event, notify }),
  respondCalendarInvitation: (chatId: string, eventId: string, recurId: number | null, accept: boolean, updatedAt: number) =>
    invoke<void>("respond_calendar_invitation", { chatId, eventId, recurId, accept, updatedAt }),
  deleteCalendarEvent: (chatId: string, eventId: string, updatedAt: number, notify: boolean) =>
    invoke<void>("delete_calendar_event", { chatId, eventId, updatedAt, notify }),
  listAlbums: (chatId: string) => invoke<Album[]>("list_albums", { chatId }),
  albumPhotos: (chatId: string, albumId: string, limit?: number) =>
    invoke<AlbumPhoto[]>("album_photos", { chatId, albumId, limit: limit ?? null }),
  createAlbum: (chatId: string, title: string) => invoke<void>("create_album", { chatId, title }),
  renameAlbum: (chatId: string, albumId: string, title: string) => invoke<void>("rename_album", { chatId, albumId, title }),
  deleteAlbum: (chatId: string, albumId: string) => invoke<void>("delete_album", { chatId, albumId }),
  deleteMessage: (messageId: string) => invoke<void>("delete_message", { messageId }),
  leaveGroup: (chatId: string) => invoke<void>("leave_group", { chatId }),
  acceptInvitation: (chatId: string) => invoke<void>("accept_invitation", { chatId }),
  acceptMessageRequest: (chatId: string) => invoke<void>("accept_message_request", { chatId }),
  deleteMessageRequest: (chatId: string) => invoke<void>("delete_message_request", { chatId }),
  rejectInvitation: (chatId: string) => invoke<void>("reject_invitation", { chatId }),
  createGroup: (name: string, mids: string[]) => invoke<string>("create_group", { name, mids }),
  inviteMembers: (chatId: string, mids: string[]) => invoke<void>("invite_members", { chatId, mids }),
  removeMember: (chatId: string, mid: string) => invoke<void>("remove_member", { chatId, mid }),
  cancelInvitation: (chatId: string, mids: string[]) => invoke<void>("cancel_invitation", { chatId, mids }),
  renameGroup: (chatId: string, name: string) => invoke<void>("rename_group", { chatId, name }),
  invitees: (chatId: string) => invoke<ChatMember[]>("invitees", { chatId }),
  chatMedia: (chatId: string, kind: "media" | "files" | "links") => invoke<Message[]>("chat_media", { chatId, kind }),
  saveText: (path: string, text: string) => invoke<void>("save_text", { path, text }),
  /** Send a copy of a message to chats; resolves to the ones that failed. */
  forwardMessage: (chatId: string, messageId: string, to: string[]) =>
    sent(invoke<{ chatId: string; error: string }[]>("forward_message", { chatId, messageId, to })),
  /** Send someone's contact card to chats; resolves to the ones that failed. */
  shareContact: (mid: string, name: string | null, to: string[]) =>
    sent(invoke<{ chatId: string; error: string }[]>("share_contact", { mid, name, to })),
  /** A link's preview card from LINE's preview service, or null. */
  linkPreview: (url: string) => invoke<LinkPreview | null>("link_preview", { url }),
  /** The name to offer when saving an attachment, with the extension of what it really is. */
  attachmentName: (chatId: string, messageId: string) => invoke<string>("attachment_name", { chatId, messageId }),
  saveAttachment: (chatId: string, messageId: string, dest: string | null = null) =>
    invoke<string>("save_attachment", { chatId, messageId, dest }),
  /** LINE-style separate windows: `albums` (tab albums/notes), `media`
   *  (tab media/links/files) or `calendar` (`post` is the day to open on). */
  openAuxWindow: (kind: "albums" | "media" | "calendar", chatId: string, title: string, tab?: string, post?: string) =>
    invoke<void>("open_aux_window", { kind, chatId, title, tab: tab ?? null, post: post ?? null }),
  /** The one photo/video viewer window; see `lib/viewer.ts`. */
  openViewer: (payload: ViewerPayload) => invoke<void>("open_viewer", { payload }),
  latestWindowsRelease: () => invoke<[string, string]>("latest_windows_release"),
  viewerPayload: () => invoke<ViewerPayload | null>("viewer_payload"),
  showMessage: (chatId: string, messageId: string) => invoke<void>("show_message", { chatId, messageId }),
  quit: () => invoke<void>("quit"),
  openPath: (path: string) => invoke<void>("open_path", { path }),
  revealPath: (path: string) => invoke<void>("reveal_path", { path }),
  cacheSize: () => invoke<number>("cache_size"),
  clearCache: () => invoke<void>("clear_cache"),
  mcpSettings: () => invoke<McpSettings>("mcp_settings"),
  setMcpSettings: (settings: McpSettings) => invoke<void>("set_mcp_settings", { settings }),
  mcpActivity: () => invoke<McpActivity[]>("mcp_activity"),
  clearMcpActivity: () => invoke<void>("clear_mcp_activity"),
  mcpSetup: () => invoke<McpSetup>("mcp_setup"),
};

/** How many stored messages a chat shows; scrolling up raises it. */
const limits = new Map<string, number>();
export const MESSAGE_PAGE = 400;
export const messageLimit = (chatId: string) => limits.get(chatId) ?? MESSAGE_PAGE;
export const setMessageLimit = (chatId: string, n: number) => limits.set(chatId, n);

export const q = {
  session: queryOptions({ queryKey: ["session"], queryFn: () => api.session().then(track) }),
  chats: queryOptions({ queryKey: ["chats"], queryFn: api.chats }),
  people: queryOptions({ queryKey: ["people"], queryFn: api.people }),
  friends: queryOptions({ queryKey: ["friends"], queryFn: api.friends }),
  messages: (chatId: string) => queryOptions({ queryKey: ["messages", chatId], queryFn: () => api.messages(chatId, messageLimit(chatId)) }),
  reads: (chatId: string) => queryOptions({ queryKey: ["reads", chatId], queryFn: () => api.reads(chatId) }),
  members: (chatId: string) => queryOptions({ queryKey: ["members", chatId], queryFn: () => api.members(chatId), staleTime: 5 * 60_000 }),
  stickers: queryOptions({ queryKey: ["stickers"], queryFn: api.stickers, staleTime: 10 * 60_000 }),
  isDemo: queryOptions({ queryKey: ["demo"], queryFn: api.isDemo }),
  analytics: queryOptions({ queryKey: ["analytics"], queryFn: api.analyticsStatus }),
  mcp: queryOptions({ queryKey: ["mcp"], queryFn: api.mcpSettings }),
  mcpActivity: queryOptions({ queryKey: ["mcp-activity"], queryFn: api.mcpActivity }),
};

export const useSession = () => useQuery(q.session).data;

// From the moment there is no session until a login succeeds, the window is
// the login page, also while a QR or password login runs. Resuming a saved
// session at launch keeps the chats on screen instead.
let loginPage = false;
function track(s: Session) {
  if (s.state === "signed_out") loginPage = true;
  else if (s.state === "signed_in" || s.state === "demo") loginPage = false;
  return s;
}
export function useLoginPage() {
  useSession();
  return loginPage;
}
export const useChatList = () => useQuery(q.chats).data;
export const usePeople = () => useQuery(q.people).data ?? {};

/** Backend events invalidate the matching queries. */
export function useBackendEvents() {
  useEffect(() => {
    const offs = [
      listen<Session>("session", (e) => queryClient.setQueryData(["session"], track(e.payload))),
      listen("chats-changed", () => {
        queryClient.invalidateQueries({ queryKey: ["chats"] });
        queryClient.invalidateQueries({ queryKey: ["people"] });
        queryClient.invalidateQueries({ queryKey: ["friends"] });
      }),
      listen("bookmarks-changed", () => queryClient.invalidateQueries({ queryKey: ["bookmarks"] })),
      listen<{ chatId: string }>("messages-changed", (e) => queryClient.invalidateQueries({ queryKey: ["messages", e.payload.chatId] })),
      listen("mcp-changed", () => {
        queryClient.invalidateQueries({ queryKey: ["mcp"] });
        queryClient.invalidateQueries({ queryKey: ["mcp-setup"] });
      }),
      listen("mcp-activity", () => {
        queryClient.invalidateQueries({ queryKey: ["mcp-activity"] });
        queryClient.invalidateQueries({ queryKey: ["mcp-setup"] });
      }),
      listen<{ chatId: string }>("reads-changed", (e) => queryClient.invalidateQueries({ queryKey: ["reads", e.payload.chatId] })),
      listen<{ chatId: string }>("members-changed", (e) => {
        queryClient.invalidateQueries({ queryKey: ["members", e.payload.chatId] });
        queryClient.invalidateQueries({ queryKey: ["invitees", e.payload.chatId] });
        queryClient.invalidateQueries({ queryKey: ["people"] });
      }),
    ];
    return () => offs.forEach((p) => p.then((off) => off()));
  }, []);
}

// WebView2 on Windows serves custom schemes as http://<scheme>.localhost.
const MEDIA = isWindows ? "http://media.localhost" : "media://localhost";

export const mediaUrl = {
  avatar: (mid: string, picture?: string | null, local?: string | null) =>
    local && !local.endsWith(".jpg")
      ? `${MEDIA}/local?path=${encodeURIComponent(local)}`
      : `${MEDIA}/avatar/${encodeURIComponent(mid)}${picture ? `?p=${encodeURIComponent(picture)}` : ""}`,
  message: (chatId: string, id: string, preview = true) =>
    `${MEDIA}/message/${encodeURIComponent(chatId)}/${encodeURIComponent(id)}${preview ? "?preview=1" : ""}`,
  local: (path: string) => `${MEDIA}/local?path=${encodeURIComponent(path)}`,
  /** A file dragged onto a chat, after `droppedFiles` saw it. */
  dropped: (path: string) => `${MEDIA}/dropped?path=${encodeURIComponent(path)}`,
  /** A LINE emoji (sticon), with `anim` its animation. */
  sticon: (productId: string, sticonId: string, version: number, anim = false) =>
    `${MEDIA}/sticon/${encodeURIComponent(productId)}/${encodeURIComponent(sticonId)}?v=${version}${anim ? "&anim=1" : ""}`,
  sticker: (id: string, anim = true) => `${MEDIA}/sticker/${encodeURIComponent(id)}${anim ? "?anim=1" : ""}`,
  pack: (id: string) => `${MEDIA}/pack/${encodeURIComponent(id)}`,
  /** A profile cover photo (OBS `myhome/c`). */
  cover: (oid: string) => `${MEDIA}/cover/${encodeURIComponent(oid)}`,
  /** An album photo, or with `video` the video itself (a photo is its still); the backend downloads it on first request. */
  album: (chatId: string, albumId: string, oid: string, video = false) =>
    `${MEDIA}/album/${encodeURIComponent(chatId)}/${encodeURIComponent(albumId)}/${encodeURIComponent(oid)}${video ? "?video=1" : ""}`,
  /** A note photo (`h`) or comment image (`cmt`). */
  /** A note photo or comment image at its OBS path, `service/namespace/objectId`. */
  note: (obs: string) => `${MEDIA}/note/${obs.split("/").map(encodeURIComponent).join("/")}`,
};

/** Backend error codes that reach the UI as they are. */
const ERROR_CODES: Record<string, string> = {
  not_logged_in: "ยังไม่ได้เชื่อม LINE ลองอีกครั้งเมื่อเชื่อมแล้ว",
  message_not_found: "ไม่พบข้อความนี้",
  empty_message: "ข้อความว่าง",
  translate_empty: "ไม่มีข้อความให้แปล",
  empty_note: "โน้ตว่าง",
  empty_comment: "ความคิดเห็นว่าง",
  bad_reaction: "ใช้รีแอคชันนี้ไม่ได้",
  invalid_liff_id: "ลิงก์ LIFF ไม่ถูกต้อง",
};

export function errorText(e: unknown): string {
  const text = typeof e === "string" ? e : e instanceof Error ? e.message : String(e);
  return ERROR_CODES[text] ?? text;
}
