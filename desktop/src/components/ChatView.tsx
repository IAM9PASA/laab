import { Menu } from "@base-ui/react/menu";
import { useQuery } from "@tanstack/react-query";
import { useHotkey } from "@tanstack/react-hotkeys";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { api, errorText, messageLimit, q, queryClient, setMessageLimit, useChatList, usePeople, useSession } from "../lib/api";
import { adjacentChat, isGroup, isKeepMemo } from "../lib/chatList";
import { findHits } from "../lib/inChatSearch";
import { closeChat, openChat } from "../lib/nav";
import { isSealedUnreadable } from "../lib/notices";
import { dismissTop, notice, setUi, ui } from "../lib/ui";
import { Announcements } from "./Announcements";
import { Bookmarks } from "./Bookmarks";
import { HeaderMenu } from "./ChatActions";
import { Composer, type ComposerHandle } from "./Composer";
import { DropDock, DropTray } from "./DropTray";
import { InvitationBar, MessageRequestBar } from "./GroupSheets";
import { RichMenu } from "./RichMenu";
import { BellSlashIcon, BookmarkIcon, ChevronIcon, CloseIcon, ExternalIcon, MoreVIcon, NoteIcon, SearchIcon, ShieldCheckIcon, SpeakerIcon } from "./Icons";
import { popupClass, Spinner } from "./kit";
import type { DroppedFile, OfficialBadge } from "../lib/types";
import type { RowContext } from "./MessageRow";
import { StickerPanel } from "./StickerPanel";
import { type Older, Timeline } from "./Timeline";

// LINE Thailand's names and colors for official account badges.
const badgeLabel: Record<OfficialBadge, string> = {
  premium: "บัญชีพรีเมียม",
  verified: "บัญชีรับรอง",
  unverified: "บัญชีทั่วไป (ยังไม่รับรอง)",
};
const badgeColor: Record<OfficialBadge, string> = {
  premium: "text-line-green",
  verified: "text-oa-verified",
  unverified: "text-secondary",
};

/** Something else (a menu or dialog) is open and owns Escape. */
const overlayOpen = () => !!document.querySelector('[role="menu"], [role="dialog"][data-open], [role="alertdialog"]');

/** Scrolling to the top shows more of the stored messages, then asks LINE
 *  for the page before them, 100 at a time. */
function useOlder(chatId: string, count: number): Older {
  const [state, setState] = useState<Older["state"]>("idle");
  useEffect(() => setState("idle"), [chatId]);
  const busy = useRef(false);
  const load = useCallback(async () => {
    if (busy.current) return;
    busy.current = true;
    setState("loading");
    try {
      const limit = messageLimit(chatId);
      const grow = count >= limit ? 200 : await api.olderMessages(chatId);
      if (grow > 0) {
        setMessageLimit(chatId, Math.max(limit, count) + grow);
        await queryClient.refetchQueries({ queryKey: ["messages", chatId] });
        setState("idle");
      } else setState("end");
    } catch {
      setState("error");
    } finally {
      busy.current = false;
    }
  }, [chatId, count]);
  return { state, load };
}

export function ChatView({ chatId, main }: { chatId: string; main: boolean }) {
  const list = useChatList();
  const chat = list?.chats.find((c) => c.id === chatId);
  const session = useSession();
  const people = usePeople();
  const group = isGroup({ id: chatId, kind: chat?.kind ?? "" });
  // A friend added a moment ago has no chat in the list yet: name the chat
  // from their profile, as the profile card did.
  const knownName = (chat && chat.name !== chat.id ? chat.name : undefined) ?? people[chatId]?.name;
  const { data: profile } = useQuery({
    queryKey: ["profile", chatId],
    queryFn: () => api.contactProfile(chatId),
    enabled: !knownName && chatId.startsWith("u"),
    staleTime: 60_000,
  });
  const { data: messages = [], error: loadError, isPending: loadingMessages } = useQuery(q.messages(chatId));
  const older = useOlder(chatId, messages.length);
  const { data: reads = {} } = useQuery(q.reads(chatId));
  const membersQuery = useQuery({ ...q.members(chatId), enabled: false });
  const members = membersQuery.data;
  const loadMembers = useCallback(() => {
    if (group && !membersQuery.data && !membersQuery.isFetching) membersQuery.refetch();
  }, [group, membersQuery]);
  const composer = useRef<ComposerHandle>(null);
  const [stickers, setStickers] = useState(false);
  const [search, setSearch] = useState<{ open: boolean; query: string; debounced: string; index: number }>({
    open: false,
    query: "",
    debounced: "",
    index: 0,
  });
  const [uploading, setUploading] = useState(false);
  // Unread divider: LINE count at open, or a Discord-style unread_from anchor.
  const [unreadFrom, setUnreadFrom] = useState<string | null>(null);
  const unreadFromRef = useRef<string | null>(null);
  unreadFromRef.current = unreadFrom;
  // Clear on scroll-to-bottom only when this visit opened with a persisted anchor
  // (not when the user just marked unread while already here).
  const openedWithUnread = useRef(false);
  // Jump the timeline to the divider only for a persisted reopen anchor.
  const [jumpToUnread, setJumpToUnread] = useState(false);
  const catchingUp = useRef(false);
  const me = session?.profile?.mid ?? "";
  const signedIn = session?.state === "signed_in";
  // The chat list changes with every message in any chat. Read it through a
  // ref so that does not rebuild `ctx` and re-render every row here; a
  // renamed friend shows up with the next change to this chat.
  const listRef = useRef(list);
  listRef.current = list;

  // Tell the backend what is on screen right away; fetch after the user
  // settles on a chat for 150 ms, so arrow-key browsing stays fast.
  useEffect(() => {
    if (main) api.setFocus(chatId, document.hasFocus());
    let cancelled = false;
    setUnreadFrom(null);
    openedWithUnread.current = false;
    setJumpToUnread(false);
    catchingUp.current = false;
    const t = setTimeout(() => {
      api
        .openChat(chatId)
        .then((r) => {
          if (cancelled) return;
          setUnreadFrom(r.unreadFrom);
          // Only a stored Discord-style anchor clears on catch-up (not LINE's first-unread).
          openedWithUnread.current = r.fromAnchor && !!r.unreadFrom;
          setJumpToUnread(r.fromAnchor && !!r.unreadFrom);
        })
        .catch(() => {});
    }, 150);
    setStickers(false);
    setSearch({ open: false, query: "", debounced: "", index: 0 });
    setUi({ bookmarksOpen: false });
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
  }, [chatId, main]);
  useEffect(() => {
    if (!main) return;
    const off = listen<boolean>("app-active", (e) => {
      api.setFocus(chatId, e.payload);
      // Ack LINE unread on focus; keep a Discord-style divider until catch-up.
      if (e.payload) {
        const anchored = !!(
          unreadFromRef.current || listRef.current?.chats.find((c) => c.id === chatId)?.unreadFrom
        );
        api.markRead(chatId, anchored).catch(() => {});
      }
    });
    return () => {
      off.then((f) => f());
      api.setFocus(null, document.hasFocus());
    };
  }, [chatId, main]);

  // Members are needed for names in groups.
  useEffect(() => {
    if (group) loadMembers();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [chatId, group]);
  const name = useCallback(
    (mid: string) => {
      if (mid === me || mid === "me") return session?.profile?.displayName || "คุณ";
      const c = listRef.current?.chats.find((x) => x.id === mid && x.name !== x.id);
      return c?.name ?? members?.find((m) => m.mid === mid)?.name ?? people[mid]?.name ?? "สมาชิก";
    },
    [me, session?.profile?.displayName, members, people],
  );
  const picture = useCallback(
    (mid: string) => members?.find((m) => m.mid === mid)?.picture ?? people[mid]?.picture ?? null,
    [members, people],
  );
  // Letter Sealing: LINE marks encrypted messages with e2eeVersion.
  const secure = useMemo(() => messages.some((m) => "e2eeVersion" in m.metadata), [messages]);
  // Sealed messages LAAB could not open, for the header menu.
  const unreadable = useMemo(() => messages.filter(isSealedUnreadable).length, [messages]);
  const byId = useMemo(() => new Map(messages.map((m) => [m.id, m])), [messages]);
  const find = useCallback((id: string) => byId.get(id), [byId]);
  const { data: bookmarks = [] } = useQuery({
    queryKey: ["bookmarks", chatId],
    queryFn: () => api.bookmarks(chatId),
    enabled: !!session && (session.state === "signed_in" || session.state === "demo"),
  });
  const bookmarkedIds = useMemo(() => new Set(bookmarks.map((b) => b.messageId)), [bookmarks]);
  const bookmarked = useCallback((id: string) => bookmarkedIds.has(id), [bookmarkedIds]);
  const onMarkUnreadFrom = useCallback((messageId: string) => {
    // Marked during this visit: divider only — don't jump or clear on scroll.
    openedWithUnread.current = false;
    setJumpToUnread(false);
    setUnreadFrom(messageId);
  }, []);
  const onCaughtUp = useCallback(() => {
    if (!openedWithUnread.current || catchingUp.current) return;
    catchingUp.current = true;
    openedWithUnread.current = false;
    setJumpToUnread(false);
    setUnreadFrom(null);
    api.markRead(chatId).catch(() => {
      catchingUp.current = false;
    });
  }, [chatId]);
  // Scanning a QR code may fix it, unless LAAB already had the user do that.
  const letterSealingStale = session?.letterSealing?.state === "stale" && !session.letterSealing.reloginTried;
  const ctx: RowContext = useMemo(
    () => ({
      chatId,
      group,
      me: me || "me",
      signedIn: signedIn || session?.state === "demo",
      name,
      picture,
      loadMembers,
      find,
      bookmarked,
      onMarkUnreadFrom,
      letterSealingStale,
    }),
    [chatId, group, me, signedIn, session?.state, name, picture, loadMembers, find, bookmarked, onMarkUnreadFrom, letterSealingStale],
  );

  // Debounce, newest hit first.
  useEffect(() => {
    const t = setTimeout(() => setSearch((s) => ({ ...s, debounced: s.query, index: 0 })), 200);
    return () => clearTimeout(t);
  }, [search.query]);
  const hits = useMemo(() => (search.open ? findHits(messages, search.debounced) : []), [messages, search.open, search.debounced]);
  const step = (dir: 1 | -1) => setSearch((s) => ({ ...s, index: Math.max(0, Math.min(hits.length - 1, s.index + dir)) }));
  const searchInput = useRef<HTMLInputElement>(null);
  const openSearch = () => {
    setSearch((s) => ({ ...s, open: true }));
    requestAnimationFrame(() => searchInput.current?.select());
  };
  const closeSearch = () => {
    setSearch({ open: false, query: "", debounced: "", index: 0 });
    composer.current?.focus();
  };

  useHotkey("Mod+F", openSearch);
  useHotkey("Mod+G", () => search.open && step(1));
  useHotkey("Mod+Shift+G", () => search.open && step(-1));

  // Escape closes the newest thing first: popovers, the mention
  // picker, in-chat search, stickers, then the chat itself (main window only).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.isComposing || e.metaKey || e.altKey || e.ctrlKey || e.shiftKey) return;
      if (dismissTop()) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      if (overlayOpen()) return;
      e.preventDefault();
      if (tray.length) return letTrayGo();
      if (composer.current?.dismissPicker()) return;
      if (search.open) return closeSearch();
      if (stickers) return setStickers(false);
      if (main) closeChat();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  });

  // Files dropped on the chat are sent one by one, through the composer so
  // a failure shows there with Retry. Files sent while an upload runs
  // wait for it, in the order they came.
  const uploadQueue = useRef(Promise.resolve());
  const pendingUploads = useRef(0);
  const sendDropped = useRef((_: string[]) => {});
  sendDropped.current = (paths: string[]) => {
    if (!paths.length) return;
    pendingUploads.current += 1;
    setUploading(true);
    uploadQueue.current = uploadQueue.current
      .then(() => composer.current?.sendFiles(paths))
      .catch((err) => notice(errorText(err)))
      .finally(() => {
        pendingUploads.current -= 1;
        if (!pendingUploads.current) setUploading(false);
      });
  };

  // Dragged files show in a dock on the message box; dropped ones wait in a
  // tray above it until they are sent, so a file dropped on the wrong chat
  // is not sent. Files dropped while the tray is open join it.
  const [dragCount, setDragCount] = useState<number | null>(null);
  const [dragFiles, setDragFiles] = useState<DroppedFile[] | null>(null);
  const [tray, setTray] = useState<DroppedFile[]>([]);
  const dragSeq = useRef(0);
  const letTrayGo = useCallback(() => {
    setTray([]);
    composer.current?.focus();
  }, []);
  const invited = useRef(false);
  invited.current = !!chat?.invited;
  const removeFromTray = useCallback((path: string) => setTray((t) => t.filter((f) => f.path !== path)), []);
  useEffect(() => setTray([]), [chatId]);

  useEffect(() => {
    const off = getCurrentWebview().onDragDropEvent((e) => {
      const p = e.payload;
      // An invitation has no message box to attach to.
      if (invited.current) return;
      if (p.type === "enter") {
        const seq = ++dragSeq.current;
        setDragCount(p.paths.length);
        setDragFiles(null);
        api
          .droppedFiles(p.paths)
          .then((files) => seq === dragSeq.current && setDragFiles(files))
          .catch(() => {});
      } else if (p.type === "leave") {
        dragSeq.current++;
        setDragCount(null);
      } else if (p.type === "drop") {
        dragSeq.current++;
        setDragCount(null);
        api
          .droppedFiles(p.paths)
          .then((files) => {
            if (!files.length && p.paths.length) notice("ส่งได้เฉพาะไฟล์ ส่งโฟลเดอร์ไม่ได้");
            setTray((t) => [...t, ...files.filter((f) => !t.some((x) => x.path === f.path))]);
          })
          .catch((err) => notice(errorText(err)));
      }
    });
    return () => {
      off.then((f) => f());
    };
  }, []);

  useEffect(() => {
    if (!main && chat)
      getCurrentWindow()
        .setTitle(chat.name)
        .catch(() => {});
  }, [main, chat]);

  const title = knownName ?? profile?.name ?? chatId;
  const { data: badge } = useQuery({
    queryKey: ["officialBadge", chatId],
    queryFn: () => api.officialBadge(chatId),
    staleTime: 60 * 60_000,
    enabled: chat?.kind === "bot" && (signedIn || session?.state === "demo"),
  });
  return (
    <div className="relative flex h-full flex-col bg-chat">
      {/* LINE for Mac: the header sits under a title-bar strip, level with
          the chat list's search box. */}
      <div className="drag h-[56px] shrink-0 win:hidden" data-tauri-drag-region />
      <header className="drag flex h-[56px] shrink-0 items-center gap-1.5 px-4" data-tauri-drag-region>
        {badge && chat?.kind === "bot" && (
          <span title={badgeLabel[badge]} className={`no-drag shrink-0 ${badgeColor[badge]}`}>
            <ShieldCheckIcon size={18} aria-label={badgeLabel[badge]} />
          </span>
        )}
        <h2 className="truncate text-[15px] font-semibold">{isKeepMemo({ id: chatId }, me) ? "Keep Memo" : title}</h2>
        {group && chat?.memberCount ? <span className="text-[15px] font-semibold">({chat.memberCount})</span> : null}
        {chat && (
          <button
            title={chat.muted ? "เปิดแจ้งเตือน" : "ปิดแจ้งเตือน"}
            onClick={() => api.setMuted(chatId, !chat.muted).catch((e) => notice(errorText(e)))}
            className="no-drag grid h-6 w-6 place-items-center text-secondary hover:text-primary"
          >
            {chat.muted ? <BellSlashIcon size={13} /> : <SpeakerIcon size={15} />}
          </button>
        )}
        {main && (
          <button
            title="เปิดในหน้าต่างใหม่"
            onClick={() => api.openChatWindow(chatId, title)}
            className="no-drag grid h-6 w-6 place-items-center text-secondary hover:text-primary"
          >
            <ExternalIcon size={15} />
          </button>
        )}
        <div className="flex-1" />
        <button
          title="บุ๊กมาร์ก (ส่วนตัว)"
          onClick={() => setUi({ sheet: { kind: "bookmarks" } })}
          className="no-drag grid h-8 w-8 place-items-center text-secondary hover:text-bookmark"
        >
          <BookmarkIcon size={17} />
        </button>
        <button
          title="ค้นหาในแชท ⌘F"
          onClick={openSearch}
          className="no-drag grid h-8 w-8 place-items-center text-secondary hover:text-primary"
        >
          <SearchIcon size={18} />
        </button>
        {group && (
          <button
            title="โน้ต"
            onClick={() => api.openAuxWindow("albums", chatId, title, "notes").catch((e) => notice(errorText(e)))}
            className="no-drag grid h-8 w-8 place-items-center text-secondary hover:text-primary"
          >
            <NoteIcon size={19} />
          </button>
        )}
        {chat && (
          <Menu.Root>
            <Menu.Trigger aria-label="เมนูแชท" className="no-drag grid h-8 w-6 place-items-center text-secondary hover:text-primary">
              <MoreVIcon size={18} />
            </Menu.Trigger>
            <Menu.Portal>
              <Menu.Positioner className="z-50" align="end" sideOffset={4}>
                <Menu.Popup className={popupClass}>
                  <HeaderMenu chat={chat} secure={secure} unreadable={unreadable} />
                </Menu.Popup>
              </Menu.Positioner>
            </Menu.Portal>
          </Menu.Root>
        )}
      </header>
      {/* ประกาศ are groups/rooms only; bookmarks stay private on this Mac. */}
      {group && !search.open && <Announcements chatId={chatId} name={name} />}
      {!search.open && <Bookmarks chatId={chatId} />}
      {search.open && (
        // LINE for Mac: a bordered field with the count and arrows inside,
        // then close, in the announcement bar's place. Opened with ⌘F, so it
        // appears at once.
        <div className="flex h-12 shrink-0 items-center gap-2 overflow-hidden px-4 shadow-[0_2px_4px_rgba(0,0,0,0.15)]">
          <label className="flex h-[30px] flex-1 items-center gap-2 rounded-[6px] border border-secondary/45 px-2.5">
            <SearchIcon size={14} className="shrink-0 text-secondary" />
            <input
              ref={searchInput}
              autoFocus
              value={search.query}
              onChange={(e) => setSearch((s) => ({ ...s, query: e.target.value }))}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                  e.preventDefault();
                  step(e.shiftKey ? -1 : 1);
                }
              }}
              placeholder="ค้นหาข้อความ, ชื่อ"
              className="selectable min-w-0 flex-1 bg-transparent text-[13px] outline-none placeholder:text-secondary"
            />
            <span className="shrink-0 text-[12.5px] text-secondary">
              {search.debounced.trim() ? (hits.length ? `${search.index + 1}/${hits.length}` : "ไม่พบ") : ""}
            </span>
            <button
              title="ผลถัดไป (เก่ากว่า) ⌘G"
              onClick={() => step(1)}
              className="grid h-6 w-5 place-items-center text-secondary hover:text-primary"
            >
              <ChevronIcon dir="up" size={13} />
            </button>
            <button
              title="ผลก่อนหน้า (ใหม่กว่า) ⇧⌘G"
              onClick={() => step(-1)}
              className="grid h-6 w-5 place-items-center text-secondary hover:text-primary"
            >
              <ChevronIcon dir="down" size={13} />
            </button>
          </label>
          <button title="ปิด (Esc)" onClick={closeSearch} className="grid h-7 w-7 place-items-center text-secondary hover:text-primary">
            <CloseIcon size={18} />
          </button>
        </div>
      )}
      {loadError && <div className="px-5 py-2 text-[12px] text-badge-red">โหลดข้อความไม่สำเร็จ: {errorText(loadError)}</div>}
      <Timeline
        messages={messages}
        loading={loadingMessages}
        failed={!!loadError}
        older={older}
        reads={reads}
        ctx={ctx}
        members={members}
        people={people}
        unreadFrom={unreadFrom}
        jumpToUnread={jumpToUnread}
        onCaughtUp={onCaughtUp}
        search={search.open && search.debounced.trim() ? { query: search.debounced, hits, index: search.index } : null}
      />
      {stickers && <StickerPanel chatId={chatId} onClose={() => setStickers(false)} />}
      {chat?.request && !chat.invited && <MessageRequestBar chat={chat} />}
      {chat?.invited ? (
        <InvitationBar chat={chat} />
      ) : (
        <div className="relative">
          <DropDock count={dragCount} files={dragFiles} />
          <DropTray
            files={tray}
            onSend={() => {
              sendDropped.current(tray.map((f) => f.path));
              letTrayGo();
            }}
            onCancel={letTrayGo}
            onRemove={removeFromTray}
          />
          <Composer
            ref={composer}
            chatId={chatId}
            group={group}
            disabled={!(signedIn || session?.state === "demo")}
            members={members}
            loadMembers={loadMembers}
            stickerOpen={stickers}
            onToggleStickers={() => setStickers((v) => !v)}
            name={name}
            picture={picture}
            toolbarExtra={chat?.kind === "bot" ? <RichMenu key={chatId} chatId={chatId} /> : undefined}
            onStep={
              main
                ? (step) => {
                    const next = adjacentChat(ui.state.visibleChatIds, chatId, step);
                    if (next) openChat(next);
                  }
                : undefined
            }
          />
        </div>
      )}
      {uploading && (
        <div className="pointer-events-none absolute right-3 bottom-3 z-20 flex items-center gap-2 rounded-full bg-black/70 px-3 py-1.5 text-[12px] text-white shadow-lg">
          <Spinner size={12} />
          <span>กำลังส่งไฟล์…</span>
        </div>
      )}
    </div>
  );
}
