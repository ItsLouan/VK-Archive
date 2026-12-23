import React, { useEffect, useRef, useState } from "react";
import {
  Bookmark,
  CircleStop,
  Download,
  ExternalLink,
  FileText,
  FolderOpen,
  Heart,
  MessageSquare,
  Newspaper,
  Pause,
  Play,
  RefreshCw,
  Repeat2,
  Search,
  X,
} from "lucide-react";
import { api } from "../api/tauri";
import type {
  AuthStatusDto,
  SyncLogEvent,
  SyncProgressEvent,
  WallAttachmentDto,
  WallPostDto,
  WallSourceDto,
} from "../types/archive";
import {
  archiveMediaUrl,
  formatBytes,
  formatError,
  formatTimestamp,
  syncStateLabel,
} from "../utils/format";

interface WallViewProps {
  auth: AuthStatusDto | null;
  progress: SyncProgressEvent;
  logs: SyncLogEvent[];
  onGoSettings: () => void;
}

type WallTab = "download" | "archive";

function sourceKey(s: WallSourceDto): string {
  return `${s.sourceKind}:${s.ownerId}`;
}

export const WallView: React.FC<WallViewProps> = ({
  auth,
  progress,
  logs,
  onGoSettings,
}) => {
  const [tab, setTab] = useState<WallTab>("download");
  const [mode, setMode] = useState<"wall" | "fave">("wall");
  const [ownerInput, setOwnerInput] = useState("");
  const [downloadMedia, setDownloadMedia] = useState(true);
  const [fullRescan, setFullRescan] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const [sources, setSources] = useState<WallSourceDto[]>([]);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [posts, setPosts] = useState<WallPostDto[]>([]);
  const [searchQuery, setSearchQuery] = useState("");
  const [loadingPosts, setLoadingPosts] = useState(false);
  const [hasMore, setHasMore] = useState(false);
  const [lightboxAtt, setLightboxAtt] = useState<WallAttachmentDto | null>(null);
  const loadSeqRef = useRef(0);

  const isWallJob = progress.mode === "wall" || progress.mode === "fave";
  const isRunning =
    progress.state === "running" ||
    progress.state === "paused" ||
    progress.state === "stopping";

  const loadSources = async () => {
    try {
      const list = await api.archiveListWallSources();
      setSources(list);
      if (list.length > 0 && !activeKey) {
        setActiveKey(sourceKey(list[0]));
      }
    } catch {
      // non-Tauri runtime
    }
  };

  useEffect(() => {
    loadSources();
  }, []);

  useEffect(() => {
    if (
      isWallJob &&
      (progress.state === "completed" ||
        progress.state === "stopped" ||
        progress.state === "error")
    ) {
      loadSources();
    }
  }, [progress.state, isWallJob]);

  const activeSource = sources.find((s) => sourceKey(s) === activeKey) ?? null;

  const loadPosts = async (reset = true) => {
    if (!activeSource) {
      setPosts([]);
      return;
    }
    const seq = ++loadSeqRef.current;
    setLoadingPosts(true);
    try {
      const offset = reset ? 0 : posts.length;
      const rows = await api.archiveGetWallPosts(
        activeSource.sourceKind,
        activeSource.sourceKind === "fave" ? null : activeSource.ownerId,
        searchQuery.trim() || null,
        100,
        offset
      );
      if (seq !== loadSeqRef.current) return;
      if (reset) {
        setPosts(rows);
      } else {
        setPosts((prev) => {
          const seen = new Set(prev.map((p) => p.id));
          return [...prev, ...rows.filter((p) => !seen.has(p.id))];
        });
      }
      setHasMore(rows.length >= 100);
    } catch (e) {
      if (seq === loadSeqRef.current) setErrorMsg(formatError(e));
    } finally {
      if (seq === loadSeqRef.current) setLoadingPosts(false);
    }
  };

  useEffect(() => {
    if (tab === "archive" && activeSource) {
      loadPosts(true);
    }
  }, [tab, activeKey]);

  useEffect(() => {
    if (!lightboxAtt) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setLightboxAtt(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [lightboxAtt]);

  const handleStart = async () => {
    setErrorMsg(null);
    setNotice(null);
    try {
      await api.syncWallStart({
        mode,
        ownerInput: mode === "wall" ? ownerInput.trim() || null : null,
        downloadMedia,
        maxPosts: null,
        fullRescan,
      });
    } catch (e) {
      setErrorMsg(formatError(e));
    }
  };

  const handleExport = async (format: "html" | "json") => {
    if (!activeSource) return;
    setErrorMsg(null);
    try {
      const res = await api.archiveExportWall(
        activeSource.sourceKind,
        activeSource.sourceKind === "fave" ? null : activeSource.ownerId,
        format
      );
      setNotice(`Экспортировано ${res.itemsExported} записей → ${res.path}`);
    } catch (e) {
      setErrorMsg(formatError(e));
    }
  };

  return (
    <div className="flex-1 flex flex-col h-full overflow-hidden">
      {/* Header */}
      <div className="px-6 py-4 border-b border-[var(--border)] bg-[var(--surface)] flex items-center justify-between gap-4 flex-wrap">
        <div>
          <h1 className="text-base font-semibold m-0">Стена и закладки</h1>
          <p className="text-xs text-[var(--text-muted)] mt-0.5 m-0">
            Архивация постов со стены профиля или сообщества и личных закладок ВКонтакте
          </p>
        </div>

        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => setTab("download")}
            className={`px-3 py-1.5 rounded-[5px] text-xs font-medium flex items-center gap-1.5 transition-colors ${
              tab === "download"
                ? "bg-[var(--accent)] text-[var(--accent-fg)]"
                : "text-[var(--text-secondary)] hover:bg-[var(--subtle-hover)]"
            }`}
          >
            <Download className="w-3.5 h-3.5" />
            <span>Скачать из ВК</span>
          </button>
          <button
            type="button"
            onClick={() => {
              setTab("archive");
              loadSources();
            }}
            className={`px-3 py-1.5 rounded-[5px] text-xs font-medium flex items-center gap-1.5 transition-colors ${
              tab === "archive"
                ? "bg-[var(--accent)] text-[var(--accent-fg)]"
                : "text-[var(--text-secondary)] hover:bg-[var(--subtle-hover)]"
            }`}
          >
            <Bookmark className="w-3.5 h-3.5" />
            <span>Архив ({sources.length})</span>
          </button>
        </div>
      </div>

      {errorMsg && (
        <div className="px-6 py-2 text-xs bg-[var(--elevated)] border-b border-[var(--border)] flex items-center justify-between">
          <span>{errorMsg}</span>
          <button type="button" onClick={() => setErrorMsg(null)}>
            ✕
          </button>
        </div>
      )}

      {notice && (
        <div className="px-6 py-2 text-xs bg-[var(--elevated)] border-b border-[var(--border)] flex items-center justify-between">
          <span>{notice}</span>
          <button type="button" onClick={() => setNotice(null)}>
            ✕
          </button>
        </div>
      )}

      {tab === "download" && (
        <div className="flex-1 overflow-y-auto p-6 space-y-5 max-w-4xl">
          {!auth?.authenticated && (
            <div className="mono-card p-5 flex items-center justify-between gap-4">
              <div className="text-xs text-[var(--text-secondary)]">
                Для загрузки стены и закладок сначала подключите аккаунт ВКонтакте.
              </div>
              <button
                type="button"
                onClick={onGoSettings}
                className="mono-btn-primary px-3 py-1.5 text-xs shrink-0"
              >
                Перейти в настройки
              </button>
            </div>
          )}

          <div className="mono-card p-5 space-y-4">
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => setMode("wall")}
                className={`px-3 py-1.5 rounded-[5px] text-xs font-medium flex items-center gap-1.5 border transition-colors ${
                  mode === "wall"
                    ? "border-[var(--accent)] bg-[var(--elevated)] text-[var(--text-primary)]"
                    : "border-[var(--border)] text-[var(--text-secondary)]"
                }`}
              >
                <Newspaper className="w-3.5 h-3.5" />
                <span>Стена (wall.get)</span>
              </button>
              <button
                type="button"
                onClick={() => setMode("fave")}
                className={`px-3 py-1.5 rounded-[5px] text-xs font-medium flex items-center gap-1.5 border transition-colors ${
                  mode === "fave"
                    ? "border-[var(--accent)] bg-[var(--elevated)] text-[var(--text-primary)]"
                    : "border-[var(--border)] text-[var(--text-secondary)]"
                }`}
              >
                <Bookmark className="w-3.5 h-3.5" />
                <span>Мои закладки (fave.get)</span>
              </button>
            </div>

            {mode === "wall" && (
              <div className="space-y-1.5">
                <label className="text-xs text-[var(--text-secondary)] block">
                  Пользователь или сообщество (оставьте пустым для своей стены)
                </label>
                <input
                  type="text"
                  value={ownerInput}
                  onChange={(e) => setOwnerInput(e.target.value)}
                  placeholder="https://vk.com/durov, @club1, id12345 или -12345"
                  className="mono-input w-full px-3 py-2 text-xs"
                />
              </div>
            )}

            <div className="flex items-center gap-5 flex-wrap text-xs text-[var(--text-secondary)]">
              <label className="flex items-center gap-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={downloadMedia}
                  onChange={(e) => setDownloadMedia(e.target.checked)}
                />
                <span>Скачивать вложенные фотографии и документы</span>
              </label>
              <label className="flex items-center gap-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={fullRescan}
                  onChange={(e) => setFullRescan(e.target.checked)}
                />
                <span>Повторить файлы с ошибками</span>
              </label>
            </div>

            <div className="flex items-center gap-2">
              {!isRunning ? (
                <button
                  type="button"
                  disabled={!auth?.authenticated}
                  onClick={handleStart}
                  className="mono-btn-primary px-4 py-2 text-xs flex items-center gap-1.5"
                >
                  <Play className="w-3.5 h-3.5" />
                  <span>
                    {mode === "fave" ? "Сохранить закладки" : "Сохранить стену"}
                  </span>
                </button>
              ) : (
                <>
                  {progress.state === "paused" ? (
                    <button
                      type="button"
                      onClick={() => api.syncResume().catch(() => {})}
                      className="mono-btn-primary px-3 py-1.5 text-xs flex items-center gap-1.5"
                    >
                      <Play className="w-3.5 h-3.5" />
                      <span>Продолжить</span>
                    </button>
                  ) : (
                    <button
                      type="button"
                      onClick={() => api.syncPause().catch(() => {})}
                      className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5"
                    >
                      <Pause className="w-3.5 h-3.5" />
                      <span>Пауза</span>
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() => api.syncStop().catch(() => {})}
                    className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5"
                  >
                    <CircleStop className="w-3.5 h-3.5" />
                    <span>Остановить</span>
                  </button>
                </>
              )}
            </div>
          </div>

          {isWallJob && (
            <div className="mono-card p-4 space-y-3 text-xs">
              <div className="flex items-center justify-between">
                <span className="font-semibold">
                  {progress.currentPeerTitle || "Архивация"}
                </span>
                <span className="font-mono-num text-[11px] text-[var(--text-muted)]">
                  {syncStateLabel(progress.state)}
                </span>
              </div>
              <div className="grid grid-cols-2 sm:grid-cols-4 gap-2 font-mono-num">
                <div className="mono-elevated p-2">
                  <div className="text-[10px] text-[var(--text-muted)]">Записей</div>
                  <div className="font-semibold mt-0.5">{progress.messagesSynced}</div>
                </div>
                <div className="mono-elevated p-2">
                  <div className="text-[10px] text-[var(--text-muted)]">Скачано файлов</div>
                  <div className="font-semibold mt-0.5">
                    {progress.filesDownloaded} / {progress.filesQueued}
                  </div>
                </div>
                <div className="mono-elevated p-2">
                  <div className="text-[10px] text-[var(--text-muted)]">Ошибок</div>
                  <div className="font-semibold mt-0.5">{progress.filesFailed}</div>
                </div>
                <div className="mono-elevated p-2">
                  <div className="text-[10px] text-[var(--text-muted)]">Объём</div>
                  <div className="font-semibold mt-0.5">
                    {formatBytes(progress.bytesDownloaded)}
                  </div>
                </div>
              </div>
              {logs.length > 0 && (
                <div className="max-h-36 overflow-y-auto mono-elevated p-2.5 font-mono-num text-[11px] space-y-1">
                  {logs.slice(-15).map((l, i) => (
                    <div key={i} className="text-[var(--text-secondary)]">
                      [{formatTimestamp(l.timestamp)}] {l.message}
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}
        </div>
      )}

      {tab === "archive" && (
        <div className="flex-1 min-h-0 flex overflow-hidden">
          {/* Sources sidebar */}
          <div className="w-64 shrink-0 border-r border-[var(--border)] bg-[var(--surface)] overflow-y-auto divide-y divide-[var(--border)]">
            {sources.length === 0 ? (
              <div className="p-4 text-xs text-[var(--text-muted)]">
                Сохранённых стен и закладок пока нет. Перейдите на вкладку «Скачать из ВК».
              </div>
            ) : (
              sources.map((src) => {
                const key = sourceKey(src);
                const active = key === activeKey;
                return (
                  <button
                    key={key}
                    type="button"
                    onClick={() => setActiveKey(key)}
                    className={`w-full px-3.5 py-2.5 text-left transition-colors ${
                      active
                        ? "bg-[var(--elevated)] border-l-2 border-l-[var(--accent)]"
                        : "hover:bg-[var(--subtle-hover)]"
                    }`}
                  >
                    <div className="flex items-center gap-1.5 text-xs font-medium truncate">
                      {src.sourceKind === "fave" ? (
                        <Bookmark className="w-3.5 h-3.5 shrink-0" />
                      ) : (
                        <Newspaper className="w-3.5 h-3.5 shrink-0" />
                      )}
                      <span className="truncate">{src.title}</span>
                    </div>
                    <div className="flex items-center justify-between font-mono-num text-[10px] text-[var(--text-muted)] mt-1">
                      <span>{src.postCount} записей</span>
                      <span>{src.downloadedAttachments} файлов</span>
                    </div>
                  </button>
                );
              })
            )}
          </div>

          {/* Posts feed */}
          <div className="flex-1 min-w-0 flex flex-col overflow-hidden">
            {activeSource && (
              <div className="px-5 py-2.5 border-b border-[var(--border)] bg-[var(--surface)] flex items-center gap-2 flex-wrap">
                <div className="relative flex-1 min-w-[200px]">
                  <Search className="w-3.5 h-3.5 text-[var(--text-muted)] absolute left-2.5 top-2" />
                  <input
                    type="text"
                    value={searchQuery}
                    onChange={(e) => setSearchQuery(e.target.value)}
                    onKeyDown={(e) => e.key === "Enter" && loadPosts(true)}
                    placeholder="Поиск по тексту записей..."
                    className="mono-input w-full pl-8 pr-3 py-1 text-xs"
                  />
                </div>
                <button
                  type="button"
                  onClick={() => loadPosts(true)}
                  className="mono-btn-secondary px-2.5 py-1 text-xs flex items-center gap-1"
                >
                  <RefreshCw className={`w-3 h-3 ${loadingPosts ? "animate-spin" : ""}`} />
                  <span>Найти</span>
                </button>
                <button
                  type="button"
                  onClick={() =>
                    api
                      .archiveOpenFolder(
                        activeSource.sourceKind === "fave"
                          ? "wall/fave"
                          : `wall/owner_${activeSource.ownerId}`
                      )
                      .catch(() => {})
                  }
                  className="mono-btn-secondary px-2.5 py-1 text-xs flex items-center gap-1"
                >
                  <FolderOpen className="w-3 h-3" />
                  <span>Папка</span>
                </button>
                <button
                  type="button"
                  onClick={() => handleExport("html")}
                  className="mono-btn-secondary px-2.5 py-1 text-xs"
                >
                  HTML
                </button>
                <button
                  type="button"
                  onClick={() => handleExport("json")}
                  className="mono-btn-secondary px-2.5 py-1 text-xs"
                >
                  JSON
                </button>
              </div>
            )}

            <div className="flex-1 overflow-y-auto p-5 space-y-3">
              {loadingPosts && posts.length === 0 ? (
                <div className="text-xs text-[var(--text-muted)]">Загрузка записей...</div>
              ) : posts.length === 0 ? (
                <div className="mono-card p-6 text-center text-xs text-[var(--text-muted)]">
                  Записи не найдены.
                </div>
              ) : (
                <>
                  {posts.map((post) => {
                    const photos = post.attachments.filter(
                      (a) => a.attType === "photo" && archiveMediaUrl(a.localPath)
                    );
                    const otherAtts = post.attachments.filter(
                      (a) => !(a.attType === "photo" && archiveMediaUrl(a.localPath))
                    );
                    return (
                      <article key={post.id} className="mono-card p-4 space-y-2.5">
                        <div className="flex items-center justify-between gap-2 text-[11px] text-[var(--text-muted)]">
                          <span className="font-semibold text-[var(--text-primary)]">
                            {post.authorName}
                            {post.itemType !== "post" && (
                              <span className="ml-2 px-1.5 py-0.5 text-[10px] border border-[var(--border)] rounded font-normal text-[var(--text-muted)]">
                                {post.itemType}
                              </span>
                            )}
                          </span>
                          <span className="font-mono-num">
                            {formatTimestamp(post.date)}
                          </span>
                        </div>

                        {post.text && (
                          <p className="text-xs leading-relaxed whitespace-pre-wrap m-0">
                            {post.text}
                          </p>
                        )}

                        {photos.length > 0 && (
                          <div className="flex flex-wrap gap-2 pt-1">
                            {photos.map((att) => {
                              const url = archiveMediaUrl(att.localPath)!;
                              return (
                                <button
                                  key={att.id}
                                  type="button"
                                  onClick={() => setLightboxAtt(att)}
                                  className="border border-[var(--border)] rounded overflow-hidden hover:border-[var(--accent)]"
                                >
                                  <img
                                    src={url}
                                    alt={att.title || ""}
                                    className="max-h-48 max-w-64 object-cover block"
                                    loading="lazy"
                                  />
                                </button>
                              );
                            })}
                          </div>
                        )}

                        {otherAtts.length > 0 && (
                          <div className="space-y-1">
                            {otherAtts.map((att) => (
                              <div
                                key={att.id}
                                className="mono-elevated px-3 py-1.5 text-xs flex items-center justify-between gap-2"
                              >
                                <span className="flex items-center gap-2 min-w-0">
                                  {att.attType === "link" ? (
                                    <ExternalLink className="w-3.5 h-3.5 shrink-0 text-[var(--text-muted)]" />
                                  ) : (
                                    <FileText className="w-3.5 h-3.5 shrink-0 text-[var(--text-muted)]" />
                                  )}
                                  <span className="truncate">
                                    {att.title || att.url || att.attType}
                                  </span>
                                </span>
                                {att.sizeBytes && (
                                  <span className="font-mono-num text-[10px] text-[var(--text-muted)] shrink-0">
                                    {formatBytes(att.sizeBytes)}
                                  </span>
                                )}
                              </div>
                            ))}
                          </div>
                        )}

                        <div className="flex items-center gap-4 text-[11px] font-mono-num text-[var(--text-muted)] pt-1 border-t border-[var(--border)]">
                          <span className="flex items-center gap-1">
                            <Heart className="w-3 h-3" /> {post.likesCount}
                          </span>
                          <span className="flex items-center gap-1">
                            <MessageSquare className="w-3 h-3" /> {post.commentsCount}
                          </span>
                          <span className="flex items-center gap-1">
                            <Repeat2 className="w-3 h-3" /> {post.repostsCount}
                          </span>
                          {post.viewsCount > 0 && <span>👁 {post.viewsCount}</span>}
                        </div>
                      </article>
                    );
                  })}

                  {hasMore && (
                    <div className="text-center pt-2">
                      <button
                        type="button"
                        disabled={loadingPosts}
                        onClick={() => loadPosts(false)}
                        className="mono-btn-secondary px-4 py-1.5 text-xs"
                      >
                        {loadingPosts ? "Загрузка..." : "Загрузить ещё"}
                      </button>
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {lightboxAtt && archiveMediaUrl(lightboxAtt.localPath) && (
        <div
          className="fixed inset-0 z-50 bg-black/85 flex items-center justify-center p-6"
          onClick={() => setLightboxAtt(null)}
        >
          <button
            type="button"
            onClick={() => setLightboxAtt(null)}
            className="absolute top-4 right-4 p-2 rounded bg-white/10 text-white hover:bg-white/20"
            aria-label="Закрыть просмотр"
          >
            <X className="w-5 h-5" />
          </button>
          <img
            src={archiveMediaUrl(lightboxAtt.localPath)!}
            alt={lightboxAtt.title || ""}
            className="max-h-[90vh] max-w-[90vw] object-contain rounded"
            onClick={(e) => e.stopPropagation()}
          />
        </div>
      )}
    </div>
  );
};
