import { useEffect, useMemo, useRef, useState } from "react";
import { api, fmt, fmtBytes, dlKey, downloads, cover as imageCover, type DownloadItem } from "../api";
import { useDownloads } from "../hooks";
import { handleArticleClick, sanitizeHtml } from "../html";
import type { Comment, CommentPage, Episode } from "../types";
import { useStore } from "../store";
import { Avatar, Empty } from "./ui";
import { ICheck, IClose, IDownload, IHeart, ISendF } from "../icons";

/* ================= 选集（含离线下载） ================= */
export function EpisodesPanel({ videoId, episodes, current, onPick, onClose, title = "", cover = "", bare = false }: {
  videoId: number; episodes: Episode[]; current: number; onPick: (ep: number) => void; onClose: () => void;
  /** 离线缓存用：写入 meta.json 的标题与封面 */
  title?: string; cover?: string;
  /** 嵌在双栏抽屉里时，隐藏自带的标题栏与底注 */
  bare?: boolean;
}) {
  const { toast } = useStore();
  const [asc, setAsc] = useState(true);
  const { items, refresh } = useDownloads(true, 1200);
  /** 正在向服务端要播放地址的集（或者批量下载进行中的集数） */
  const [pending, setPending] = useState<Set<number>>(new Set());
  const [batching, setBatching] = useState(false);
  const list = asc ? episodes : [...episodes].reverse();

  const mine = useMemo(() => {
    const map = new Map<number, DownloadItem>();
    items.forEach((i) => { if (i.video_id === videoId) map.set(i.ep, i); });
    return map;
  }, [items, videoId]);

  const doneEps = useMemo(
    () => [...mine.values()].filter((i) => i.status === "done"),
    [mine],
  );
  const doneBytes = doneEps.reduce((sum, i) => sum + (i.bytes || 0), 0);
  const busyEps = [...mine.values()].filter((i) => i.status === "running" || i.status === "queued");

  /** 点下载图标：未下载→下载；进行中→取消；已完成→不动（删除在「我的下载」里做） */
  const toggle = async (ep: number) => {
    const state = mine.get(ep);
    if (state?.status === "done") { toast("已离线缓存，可在「我的下载」里管理"); return; }
    if (state?.status === "running" || state?.status === "queued") {
      await downloads.cancel(dlKey(videoId, ep)).catch(() => {});
      refresh();
      return;
    }
    setPending((s) => new Set(s).add(ep));
    try {
      const info = await api.play(videoId, ep);
      if (!info?.video_url) throw new Error("这一集暂时没有可用的播放地址");
      await downloads.start(videoId, ep, title || info.title || `第 ${ep} 集`, cover, info.video_url);
      toast(`第 ${ep} 集已加入下载`, "ok");
    } catch (e) {
      toast((e as Error).message || "下载失败", "info");
    } finally {
      setPending((s) => { const n = new Set(s); n.delete(ep); return n; });
      refresh();
    }
  };

  /** 批量下载：跳过已完成/进行中/等待中的集，逐个拿地址（不并发打接口） */
  const downloadAll = async () => {
    const todo = episodes
      .map((e) => e.ep_num)
      .filter((ep) => {
        const s = mine.get(ep);
        return !s || s.status === "error" || s.status === "canceled";
      });
    if (!todo.length) { toast("全部集数都已下载", "ok"); return; }
    setBatching(true);
    let started = 0;
    for (const ep of todo) {
      try {
        const info = await api.play(videoId, ep);
        if (!info?.video_url) continue;
        await downloads.start(videoId, ep, title || info.title || `第 ${ep} 集`, cover, info.video_url);
        started += 1;
      } catch {
        /* 单集失败不打断整批 */
      }
      refresh();
    }
    setBatching(false);
    toast(started ? `已加入 ${started} 集下载` : "没有成功加入任何一集", started ? "ok" : "info");
  };

  return (
    <div className="flex flex-col h-full">
      {bare ? (
        <div className="shrink-0 flex items-center gap-2 px-4 pb-2">
          <span className="text-[10.5px] text-mut">共 {episodes.length} 集</span>
          {doneEps.length > 0 && <span className="text-[10.5px] text-mint">已存 {doneEps.length}</span>}
          <button onClick={() => setAsc((v) => !v)} className="ml-auto text-[11px] text-primary pressable">{asc ? "倒序" : "正序"}</button>
          <button onClick={downloadAll} disabled={batching}
            className="text-[11px] text-primary pressable disabled:opacity-40">{batching ? "加入中…" : "全部下载"}</button>
        </div>
      ) : (
        <div className="shrink-0 flex items-center gap-2 px-4 h-12">
          <span className="text-[13.5px] font-bold text-on">选集</span>
          <span className="text-[10.5px] text-mut">共 {episodes.length} 集</span>
          {doneEps.length > 0 && <span className="text-[10.5px] text-mint">已存 {doneEps.length}</span>}
          <button onClick={() => setAsc((v) => !v)} className="ml-auto text-[11px] text-primary pressable">{asc ? "倒序" : "正序"}</button>
          <button onClick={downloadAll} disabled={batching}
            className="text-[11px] text-primary pressable disabled:opacity-40">{batching ? "加入中…" : "全部下载"}</button>
          <button onClick={onClose} aria-label="关闭" className="w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
            <IClose size={13} />
          </button>
        </div>
      )}
      <div className="flex-1 scroll-y px-4 pb-4">
        <div className="grid grid-cols-4 gap-2">
          {list.map((e) => {
            const state = mine.get(e.ep_num);
            const active = e.ep_num === current;
            const running = state?.status === "running" || state?.status === "queued" || pending.has(e.ep_num);
            const pct = state && state.status === "running" ? Math.round((state.progress || 0) * 100) : 0;
            return (
              <div key={e.ep_num}
                className={`h-10 rounded-(--r-sm) flex items-center pl-2.5 pr-0.5 ${active ? "bg-primary text-on-primary" : "bg-s3 text-on/80"}`}>
                <button onClick={() => onPick(e.ep_num)}
                  className="flex-1 h-full text-left text-[12px] font-semibold tabular-nums">{e.ep_num}</button>
                <button onClick={() => toggle(e.ep_num)} aria-label={
                  state?.status === "done" ? `第 ${e.ep_num} 集已下载` : running ? `取消下载第 ${e.ep_num} 集` : `下载第 ${e.ep_num} 集`
                } className="w-6 h-6 flex items-center justify-center pressable">
                  {state?.status === "done" ? (
                    <ICheck size={12} className={active ? "text-on-primary" : "text-mint"} />
                  ) : running ? (
                    <span className={`text-[8.5px] tabular-nums ${active ? "text-on-primary" : "text-primary"}`}>{pct}%</span>
                  ) : state?.status === "error" ? (
                    <IDownload size={12} className="text-danger" />
                  ) : (
                    <IDownload size={12} className={active ? "text-on-primary/80" : "text-mut"} />
                  )}
                </button>
              </div>
            );
          })}
        </div>
        {!episodes.length && <div className="text-center text-[11.5px] text-dim py-8">暂无剧集</div>}
      </div>
      {!bare && (
        <div className="shrink-0 px-4 py-2.5 text-[10.5px] text-dim bg-s2/60">
          剧集 ID {videoId} · 点集数即切换播放
          {doneBytes > 0 && ` · 已占用 ${fmtBytes(doneBytes)}`}
          {busyEps.length > 0 && ` · ${busyEps.length} 集下载中`}
        </div>
      )}
    </div>
  );
}

/* ================= 评论 ================= */
export function CommentsPanel({ videoId, ep, total, kind = "video", onClose }: {
  videoId: number; ep: number; total: number; kind?: "video" | "post"; onClose: () => void;
}) {
  const { user, setLoginOpen, toast } = useStore();
  const [items, setItems] = useState<Comment[]>([]);
  const [page, setPage] = useState(0);
  const [pages, setPages] = useState(1);
  const [loading, setLoading] = useState(false);
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const load = async (p: number) => {
    setLoading(true);
    try {
      const res: CommentPage | null = kind === "post"
        ? await api.postComments(videoId, p, 20)
        : await api.comments(videoId, ep, p, 20);
      setItems((prev) => {
        const base = p === 1 ? [] : prev;
        const seen = new Set(base.map((x) => x.id));
        return [...base, ...(res?.items || []).filter((x) => !seen.has(x.id))];
      });
      setPage(p);
      setPages(res?.pagination?.pages || 1);
    } catch {
      if (p === 1) setItems([]);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => { load(1); /* eslint-disable-next-line */ }, [videoId, ep, kind]);

  const send = async () => {
    const t = text.trim();
    if (!t) return;
    if (!user) { setLoginOpen(true); return; }
    setSending(true);
    try {
      await api.commentSend(videoId, ep, t);
      setText("");
      toast("评论已提交，审核通过后展示", "ok");
      load(1);
    } catch (e) {
      toast((e as Error).message || "评论失败", "info");
    } finally {
      setSending(false);
    }
  };

  return (
    <div className="flex flex-col h-full">
      <div className="shrink-0 flex items-center gap-2 px-4 h-12">
        <span className="text-[13.5px] font-bold text-on">评论</span>
        <span className="text-[10.5px] text-mut">{fmt(total)} · 第 {ep} 集</span>
        <button onClick={onClose} aria-label="关闭" className="ml-auto w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
          <IClose size={13} />
        </button>
      </div>

      <div className="flex-1 scroll-y px-4">
        {items.length ? items.map((c) => (
          <div key={c.id} className="flex gap-2.5 py-3 border-b border-s3 last:border-0">
            <Avatar size={32} name={c.nickname} hue={(c.user_id * 37) % 360} />
            <div className="flex-1 min-w-0">
              <div className="flex items-center gap-1.5">
                <span className="text-[11.5px] font-semibold text-on/90">{c.nickname}</span>
                <span className="text-[10px] text-dim">{c.time}</span>
              </div>
              <p className="text-[12.5px] text-on/80 mt-1 leading-relaxed whitespace-pre-wrap">{c.text}</p>
              <div className="flex items-center gap-3 mt-1.5 text-[10.5px] text-dim">
                <span className="flex items-center gap-1"><IHeart size={11} />{c.like_count || 0}</span>
                {c.reply_count > 0 && <span>{c.reply_count} 条回复</span>}
              </div>
            </div>
          </div>
        )) : loading ? (
          <div className="flex justify-center py-10"><div className="w-7 h-7 spinner" /></div>
        ) : (
          <Empty icon={<IHeart size={22} />} title="还没有评论" sub="来抢第一个沙发" />
        )}
        {items.length > 0 && (
          <div className="flex justify-center py-4">
            {loading ? <div className="w-5 h-5 spinner" />
              : page < pages ? (
                <button onClick={() => load(page + 1)} className="px-4 h-8 rounded-(--r-ctl) bg-s3 text-[11.5px] text-on/80 pressable">查看更多</button>
              ) : <span className="text-[10.5px] text-dim">— 到底啦 —</span>}
          </div>
        )}
      </div>

      <form className="shrink-0 flex items-center gap-2 px-3 py-2.5 bg-s2/70" onSubmit={(e) => { e.preventDefault(); send(); }}>
        <Avatar size={30} name={user?.nickname || "我"} hue={322} />
        <input ref={inputRef} value={text} onChange={(e) => setText(e.target.value)}
          onFocus={() => { if (!user) setLoginOpen(true); }}
          placeholder={user ? "说点什么…" : "登录后参与评论"}
          className="flex-1 min-w-0 h-9 rounded-(--r-ctl) bg-s4 px-3.5 text-[12.5px] text-on placeholder-dim outline-none focus:bg-s3" />
        <button type="submit" disabled={!text.trim() || sending}
          className={`w-9 h-9 rounded-full flex items-center justify-center pressable ${text.trim() ? "brand-grad glow-neon" : "bg-s3 text-dim"}`}>
          {sending ? <span className="w-4 h-4 spinner" /> : <ISendF size={16} />}
        </button>
      </form>
    </div>
  );
}
/* ================= 图文正文（吃瓜） ================= */
export function ArticlePanel({ title, html, cover, hot, onClose }: {
  title: string; html: string; cover?: string; hot?: number; onClose: () => void;
}) {
  const { toast, strictSecurity } = useStore();
  const safeHtml = useMemo(() => sanitizeHtml(html), [html, strictSecurity]);
  const openSafeLink = (url: string) => {
    api.openUrl(url).catch(() => {
      navigator.clipboard?.writeText(url).then(() => toast("链接已复制", "ok")).catch(() => {});
    });
  };
  return (
    <div className="flex flex-col h-full">
      <div className="shrink-0 flex items-center gap-2 px-4 h-12">
        <span className="text-[13.5px] font-bold text-on">图文详情</span>
        {hot ? <span className="text-[10.5px] text-mut">{fmt(hot)} 热度</span> : null}
        <button onClick={onClose} aria-label="关闭" className="ml-auto w-7 h-7 rounded-full bg-s3 flex items-center justify-center text-mut pressable">
          <IClose size={13} />
        </button>
      </div>
      <div className="flex-1 scroll-y px-4 pb-6">
        {cover && <img src={imageCover(cover)} alt="" className="w-full rounded-(--r-md) mb-3 object-cover" />}
        <h2 className="text-[16px] font-bold text-on leading-snug">{title}</h2>
        <div className="article-body mt-3" onClick={(e) => handleArticleClick(e, openSafeLink)} dangerouslySetInnerHTML={{ __html: safeHtml }} />
        {!safeHtml && <p className="text-[12px] text-dim mt-4">这篇内容没有正文，可能只有图片或视频。</p>}
      </div>
    </div>
  );
}
