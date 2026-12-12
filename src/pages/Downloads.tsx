import { useEffect, useState } from "react";
import { api, isMobile, type DownloadTask } from "../api";
import { useStore } from "../store";
import { Empty } from "../components/ui";
import { IBack, IDownload, IPauseF, IPlayF, ITrash } from "../icons";

const STATUS_LABEL: Record<DownloadTask["status"], string> = {
  queued: "排队中",
  downloading: "下载中",
  paused: "已暂停",
  completed: "已完成",
  failed: "失败",
};

function fmtBytes(n: number) {
  if (!n) return "0 B";
  if (n >= 1 << 30) return `${(n / (1 << 30)).toFixed(2)} GB`;
  if (n >= 1 << 20) return `${(n / (1 << 20)).toFixed(1)} MB`;
  if (n >= 1 << 10) return `${(n / (1 << 10)).toFixed(0)} KB`;
  return `${n} B`;
}

export default function DownloadsPage({ onBack, wide }: { onBack: () => void; wide: boolean }) {
  const { toast } = useStore();
  const [tasks, setTasks] = useState<DownloadTask[]>([]);

  useEffect(() => {
    let alive = true;
    let un: (() => void) | undefined;
    api.downloadList().then((t) => { if (alive) setTasks(t); }).catch(() => {});
    import("@tauri-apps/api/event").then(({ listen }) =>
      listen<DownloadTask[]>("download-tasks", (e) => { if (alive) setTasks(e.payload); }),
    ).then((u) => { if (alive) un = u; else u(); }).catch(() => {});
    return () => { alive = false; un?.(); };
  }, []);

  const act = async (fn: () => Promise<unknown>, errMsg: string) => {
    try { await fn(); } catch (e) { toast(`${errMsg}：${(e as Error).message}`, "info"); }
    api.downloadList().then(setTasks).catch(() => {});
  };

  return (
    <div className="absolute inset-0 bg-bg flex flex-col">
      <div className="shrink-0 px-3 pb-2 flex items-center gap-1" style={{ paddingTop: "calc(var(--sat, 0px) + 10px)" }}>
        <button onClick={onBack} aria-label="返回" className="w-10 h-10 rounded-full flex items-center justify-center text-on hover:bg-s3 pressable">
          <IBack size={20} />
        </button>
        <div className="text-[20px] font-bold text-on">下载中心</div>
        <span className="text-[11px] text-mut ml-1">同时下载 2 个，其余排队</span>
      </div>

      <div className={`flex-1 scroll-y px-4 pb-24 ${wide ? "max-w-[760px] w-full mx-auto" : ""}`}>
        {!tasks.length ? (
          <Empty icon={<IDownload size={24} />} title="还没有下载任务"
            sub="在播放页点下载，或选集里多选下载，任务会出现在这里" />
        ) : tasks.map((t) => {
          const pct = t.status === "completed" ? 100
            : t.total_segments ? Math.round((t.done_segments.length / t.total_segments) * 100) : 0;
          return (
            <div key={t.id} className="rounded-(--r-md) bg-s1 elev-1 p-3.5 mb-2.5">
              <div className="flex items-start gap-2">
                <div className="flex-1 min-w-0">
                  <div className="text-[13.5px] font-semibold text-on clamp-2 leading-snug">{t.title}</div>
                  <div className="text-[11px] text-mut mt-1">
                    {STATUS_LABEL[t.status]}
                    {t.status !== "completed" && t.total_segments > 0 && ` · ${pct}%（${t.done_segments.length}/${t.total_segments} 分片）`}
                    {` · ${fmtBytes(t.bytes_done)}`}
                    {t.status === "downloading" && t.speed > 0 && ` · ${fmtBytes(t.speed)}/s`}
                  </div>
                  {t.status === "failed" && t.error && (
                    <div className="text-[11px] text-red-400 mt-0.5 clamp-2">{t.error}</div>
                  )}
                  {t.path && <div className="text-[10.5px] text-dim mt-0.5 break-all">{t.path}</div>}
                </div>
                <span className={`shrink-0 text-[10.5px] font-bold px-2 py-0.5 rounded-full ${
                  t.status === "completed" ? "bg-primary text-on-primary"
                  : t.status === "failed" ? "bg-red-500/20 text-red-400"
                  : "bg-s3 text-mut"}`}>{STATUS_LABEL[t.status]}</span>
              </div>

              {t.status !== "completed" && (
                <div className="mt-2.5 h-1.5 rounded-full bg-s3 overflow-hidden">
                  <div className="h-full bg-primary transition-all" style={{ width: `${pct}%` }} />
                </div>
              )}

              <div className="flex gap-2 mt-3">
                {(t.status === "downloading" || t.status === "queued") && (
                  <button onClick={() => act(() => api.downloadPause(t.id), "暂停失败")}
                    className="flex items-center gap-1 h-8 px-3 rounded-(--r-ctl) bg-s3 text-[12px] font-semibold text-on/85 pressable">
                    <IPauseF size={11} />暂停
                  </button>
                )}
                {(t.status === "paused" || t.status === "failed") && (
                  <button onClick={() => act(() => api.downloadResume(t.id), "继续失败")}
                    className="flex items-center gap-1 h-8 px-3 rounded-(--r-ctl) bg-primary text-on-primary text-[12px] font-bold pressable">
                    <IPlayF size={11} />{t.status === "failed" ? "重试" : "继续"}
                  </button>
                )}
                {t.status === "completed" && (
                  <>
                    <button onClick={() => act(() => api.downloadOpen(t.id), "打开失败")}
                      className="flex items-center gap-1 h-8 px-3 rounded-(--r-ctl) bg-primary text-on-primary text-[12px] font-bold pressable">
                      <IPlayF size={11} />打开文件
                    </button>
                    {!isMobile && (
                      <button onClick={() => act(() => api.downloadReveal(t.id), "打开位置失败")}
                        className="h-8 px-3 rounded-(--r-ctl) bg-s3 text-[12px] font-semibold text-on/85 pressable">
                        打开所在位置
                      </button>
                    )}
                  </>
                )}
                <button onClick={() => act(() => api.downloadDelete(t.id), "删除失败")}
                  className="ml-auto flex items-center gap-1 h-8 px-3 rounded-(--r-ctl) bg-s3 text-[12px] font-semibold text-mut pressable">
                  <ITrash size={13} />{t.status === "completed" ? "删除" : "取消"}
                </button>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
