import { useMemo, useState } from "react";
import { cover as coverUrl, downloads as dl, dlKey, fmtBytes, type DownloadItem, type ExportInfo } from "../api";
import { useDownloads } from "../hooks";
import { useStore } from "../store";
import { Empty, Img } from "../components/ui";
import { IBack, IClose, IDownload, ITrash } from "../icons";

type Group = {
  videoId: number;
  title: string;
  cover: string;
  items: DownloadItem[];
  bytes: number;
};

/* 我的下载：按剧集聚合已离线 / 下载中的内容。
   入口：「我的」页；播放时 Feed 会优先用本地播放列表（见 api.downloads.localUrl）。 */
export default function Downloads({ onBack }: { onBack: () => void; wide: boolean }) {
  const { push, toast } = useStore();
  const { items, refresh } = useDownloads(true, 900);
  const [removing, setRemoving] = useState("");
  const [exporting, setExporting] = useState("");
  const [lastExport, setLastExport] = useState<ExportInfo | null>(null);

  const groups = useMemo<Group[]>(() => {
    const map = new Map<number, Group>();
    for (const it of items) {
      const g = map.get(it.video_id) ?? {
        videoId: it.video_id, title: it.title, cover: it.cover, items: [], bytes: 0,
      };
      g.items.push(it);
      if (it.status === "done") g.bytes += it.bytes || 0;
      if (!g.title && it.title) g.title = it.title;
      if (!g.cover && it.cover) g.cover = it.cover;
      map.set(it.video_id, g);
    }
    const list = [...map.values()];
    for (const g of list) g.items.sort((a, b) => a.ep - b.ep);
    return list.sort((a, b) => {
      const at = (g: Group) => Math.max(0, ...g.items.map((i) => i.at));
      return at(b) - at(a);
    });
  }, [items]);

  const done = items.filter((i) => i.status === "done");
  const doneBytes = done.reduce((s, i) => s + (i.bytes || 0), 0);
  const running = items.filter((i) => i.status === "running" || i.status === "queued");

  const play = (it: DownloadItem) =>
    push({ kind: "feed", videoIds: [it.video_id], index: 0, title: "我的下载", startEp: it.ep });

  const remove = async (it: DownloadItem) => {
    const k = dlKey(it.video_id, it.ep);
    setRemoving(k);
    try {
      await dl.remove(it.video_id, it.ep);
      await refresh();
      toast(`第 ${it.ep} 集已删除`, "ok");
    } catch (e) {
      toast((e as Error).message || "删除失败", "info");
    } finally {
      setRemoving("");
    }
  };

  const cancel = async (it: DownloadItem) => {
    await dl.cancel(dlKey(it.video_id, it.ep)).catch(() => {});
    refresh();
  };

  const exportEp = async (it: DownloadItem) => {
    if (exporting) return;
    const k = dlKey(it.video_id, it.ep);
    setExporting(k);
    try {
      const info = await dl.exportMp4(it.video_id, it.ep);
      setLastExport(info);
      toast(
        info.via === "ffmpeg"
          ? `已导出 ${info.name} · ${fmtBytes(info.bytes)}`
          : `本机没有 ffmpeg，已合并为 ${info.name}（${info.ext.toUpperCase()} 单文件）`,
        "ok",
      );
    } catch (e) {
      toast((e as Error).message || "导出失败", "info");
    } finally {
      setExporting("");
    }
  };

  return (
    <div className="absolute inset-0 bg-bg flex flex-col">
      <div className="shrink-0 px-4 pb-2 flex items-center" style={{ paddingTop: "calc(var(--sat, 0px) + 14px)" }}>
        <button onClick={onBack} aria-label="返回" className="w-10 h-10 -ml-2 rounded-full flex items-center justify-center text-on hover:bg-s3 pressable">
          <IBack size={20} />
        </button>
        <div className="ml-1">
          <div className="text-[20px] font-bold text-on leading-none">我的下载</div>
          <div className="text-[10.5px] text-mut mt-1">
            {done.length ? `${done.length} 集 · ${fmtBytes(doneBytes)}` : "还没有离线内容"}
            {running.length > 0 && ` · ${running.length} 集下载中`}
          </div>
        </div>
      </div>

      {lastExport && (
        <div className="shrink-0 mx-4 mb-2 rounded-(--r-sm) bg-s3 px-3 py-2">
          <div className="flex items-center gap-2">
            <span className="text-[11px] font-semibold text-on truncate">
              已导出 {lastExport.name} · {fmtBytes(lastExport.bytes)}
            </span>
            <button
              onClick={() => navigator.clipboard?.writeText(lastExport.path).then(() => toast("路径已复制", "ok")).catch(() => {})}
              className="ml-auto shrink-0 text-[10px] text-primary pressable">
              复制路径
            </button>
          </div>
          <div className="text-[10px] text-mut mt-1 break-all select-text">{lastExport.path}</div>
          {lastExport.via !== "ffmpeg" && (
            <div className="text-[10px] text-dim mt-1">未找到 ffmpeg，本次是无损拼接（未重封装为 MP4）</div>
          )}
        </div>
      )}

      <div className="flex-1 scroll-y px-4 pt-2 pb-24">
        {groups.length === 0 ? (
          <Empty
            icon={<IDownload size={24} />}
            title="还没有下载内容"
            sub="在播放页的选集面板里点每集右侧的下载按钮，下好之后断网也能看"
            action="去逛逛" onAction={() => push({ kind: "ranks" })}
          />
        ) : (
          <div className="flex flex-col gap-3">
            {groups.map((g) => (
              <div key={g.videoId} className="rounded-(--r-md) bg-s1 elev-1 p-3 a-rise">
                <div className="flex gap-3">
                  <div className="relative w-12 shrink-0 rounded-(--r-sm) overflow-hidden bg-s3" style={{ aspectRatio: "3 / 4" }}>
                    <Img src={coverUrl(g.cover)} />
                  </div>
                  <div className="flex-1 min-w-0">
                    <div className="text-[13px] font-bold text-on leading-snug clamp-2">{g.title || `视频 ${g.videoId}`}</div>
                    <div className="text-[10.5px] text-mut mt-1">
                      {g.items.filter((i) => i.status === "done").length} 集已离线 · {fmtBytes(g.bytes)}
                    </div>
                  </div>
                </div>

                <div className="flex flex-wrap gap-1.5 mt-2.5">
                  {g.items.map((it) => {
                    const key = dlKey(it.video_id, it.ep);
                    const busy = it.status === "running" || it.status === "queued";
                    const failed = it.status === "error" || it.status === "canceled";
                    return (
                      <div key={it.ep}
                        className={`h-8 rounded-full flex items-center pl-2.5 pr-0.5 gap-0.5 ${failed ? "bg-danger/15" : busy ? "bg-s3" : "bg-s3"}`}>
                        {busy ? (
                          <span className="text-[10.5px] text-primary tabular-nums w-[46px]">
                            {Math.round((it.progress || 0) * 100)}%
                          </span>
                        ) : (
                          <button onClick={() => play(it)} className="text-[10.5px] font-semibold text-on/85 pressable">
                            第 {it.ep} 集
                          </button>
                        )}
                        {it.status === "done" && (
                          <button
                            onClick={() => exportEp(it)}
                            disabled={!!exporting}
                            aria-label={`导出第 ${it.ep} 集为视频文件`}
                            title="把这一集合并成单个视频文件"
                            className="h-6 px-1.5 rounded-full text-[9px] font-bold text-primary bg-primary/15 pressable disabled:opacity-40">
                            {exporting === key ? "…" : "MP4"}
                          </button>
                        )}
                        <button
                          onClick={() => (busy ? cancel(it) : remove(it))}
                          disabled={removing === key}
                          aria-label={busy ? `取消第 ${it.ep} 集下载` : `删除第 ${it.ep} 集`}
                          className="w-6 h-6 rounded-full flex items-center justify-center text-mut pressable disabled:opacity-40">
                          {busy ? <IClose size={11} /> : <ITrash size={11} />}
                        </button>
                      </div>
                    );
                  })}
                </div>

                {g.items.some((i) => i.status === "error") && (
                  <div className="text-[10px] text-danger mt-2">
                    {g.items.find((i) => i.status === "error")?.error || "部分集数下载失败"}
                  </div>
                )}
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
