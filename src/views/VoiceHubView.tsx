import React, { useEffect, useMemo, useRef, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  CircleStop,
  Cpu,
  Download,
  ExternalLink,
  FolderOpen,
  Play,
  RefreshCw,
  Search,
} from "lucide-react";
import { api } from "../api/tauri";
import { VoicePlayer } from "../components/VoicePlayer";
import type {
  AppSettings,
  PeerRecord,
  VoiceMessageItemDto,
  WhisperDownloadProgressEvent,
  WhisperProgressEvent,
  WhisperStatusDto,
} from "../types/archive";
import { formatBytes, formatError, formatTimestamp } from "../utils/format";

interface VoiceHubViewProps {
  settings: AppSettings;
  onSettingsChange: (s: AppSettings) => void;
}

export const VoiceHubView: React.FC<VoiceHubViewProps> = ({
  settings,
  onSettingsChange,
}) => {
  const [peers, setPeers] = useState<PeerRecord[]>([]);
  const [peerId, setPeerId] = useState<number | null>(null);
  const [transcriptFilter, setTranscriptFilter] = useState<string>("all");
  const [query, setQuery] = useState("");
  const [items, setItems] = useState<VoiceMessageItemDto[]>([]);
  const [loading, setLoading] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);

  // Whisper offline transcription state
  const [showWhisper, setShowWhisper] = useState(false);
  const [whisperStatus, setWhisperStatus] = useState<WhisperStatusDto | null>(null);
  const [whisperProgress, setWhisperProgress] = useState<WhisperProgressEvent | null>(null);
  const [modelDownloadProg, setModelDownloadProg] =
    useState<WhisperDownloadProgressEvent | null>(null);
  const [downloadingModel, setDownloadingModel] = useState(false);

  const loadWhisperStatus = async () => {
    try {
      const st = await api.whisperGetStatus();
      setWhisperStatus(st);
    } catch {
      // non-Tauri runtime
    }
  };

  const loadVoice = async () => {
    setLoading(true);
    try {
      const list = await api.archiveListVoiceMessages({
        peerId,
        transcriptFilter,
        query: query.trim() || null,
        limit: 500,
      });
      setItems(list);
    } catch (e) {
      setNotice(formatError(e));
    } finally {
      setLoading(false);
    }
  };

  const loadVoiceRef = useRef(loadVoice);
  loadVoiceRef.current = loadVoice;

  useEffect(() => {
    let disposed = false;
    api.archiveListPeers().then((list) => {
      if (!disposed) setPeers(list);
    }).catch(() => {});
    loadWhisperStatus();

    let unlistenProg: (() => void) | null = null;
    let unlistenDl: (() => void) | null = null;
    api.onWhisperProgress((ev) => {
      if (disposed) return;
      setWhisperProgress(ev);
      if (ev.state === "completed" || ev.state === "stopped") {
        loadVoiceRef.current();
        loadWhisperStatus();
      }
    }).then((fn) => {
      if (disposed) fn();
      else unlistenProg = fn;
    });
    api.onWhisperDownloadProgress((ev) => {
      if (!disposed) setModelDownloadProg(ev);
    }).then((fn) => {
      if (disposed) fn();
      else unlistenDl = fn;
    });
    return () => {
      disposed = true;
      unlistenProg?.();
      unlistenDl?.();
    };
  }, []);

  useEffect(() => {
    loadVoice();
  }, [peerId, transcriptFilter]);

  const untranscribedDownloadedCount = useMemo(
    () =>
      items.filter(
        (i) =>
          (!i.transcript || !i.transcript.trim()) &&
          Boolean(i.localPath) &&
          i.downloadStatus === "downloaded"
      ).length,
    [items]
  );

  const activeModelInfo = useMemo(
    () => whisperStatus?.models.find((m) => m.id === settings.whisperModel) ?? null,
    [whisperStatus, settings.whisperModel]
  );

  const isWhisperRunning =
    whisperProgress?.state === "running" || Boolean(whisperStatus?.running);

  const handleUpdateWhisperSettings = async (patch: Partial<AppSettings>) => {
    try {
      const updated = await api.settingsUpdate({ ...settings, ...patch });
      onSettingsChange(updated);
      await loadWhisperStatus();
    } catch (e) {
      setNotice(formatError(e));
    }
  };

  const handlePickWhisperBinary = async () => {
    const picked = await openDialog({ directory: false, multiple: false });
    if (picked && typeof picked === "string") {
      await handleUpdateWhisperSettings({ whisperBinaryPath: picked });
      setNotice(`Указан whisper-cli: ${picked}`);
    }
  };

  const handleDownloadModel = async () => {
    setDownloadingModel(true);
    setModelDownloadProg(null);
    setNotice(null);
    try {
      const info = await api.whisperDownloadModel(settings.whisperModel);
      setNotice(
        `Модель ${info.fileName} скачана (${formatBytes(info.fileSizeBytes ?? 0)}).`
      );
      await loadWhisperStatus();
    } catch (e) {
      setNotice(formatError(e));
    } finally {
      setDownloadingModel(false);
      setModelDownloadProg(null);
    }
  };

  const handleTranscribe = async (attachmentIds?: number[]) => {
    setNotice(null);
    try {
      await api.whisperTranscribeStart({
        peerId: attachmentIds ? null : peerId,
        attachmentIds: attachmentIds ?? null,
        modelId: settings.whisperModel,
        language: settings.whisperLanguage,
      });
      setShowWhisper(true);
    } catch (e) {
      setNotice(formatError(e));
    }
  };

  const handleExportTranscripts = async (format: "txt" | "md" | "json") => {
    try {
      const res = await api.archiveExportTranscripts(peerId, format);
      setNotice(`Выгружено расшифровок: ${res.itemsExported} → ${res.path}`);
    } catch (e) {
      setNotice(formatError(e));
    }
  };

  return (
    <div className="flex-1 flex flex-col h-full overflow-hidden p-5 gap-4">
      <div className="flex items-center justify-between flex-wrap gap-3">
        <div>
          <h1 className="text-lg font-semibold m-0">Голосовые сообщения</h1>
          <p className="text-xs text-[var(--text-secondary)] m-0 mt-0.5">
            Прослушивание, офлайн-расшифровка через whisper.cpp и выгрузка текстов
          </p>
        </div>

        <div className="flex items-center gap-1.5 flex-wrap">
          <button
            type="button"
            onClick={() => {
              setShowWhisper((v) => !v);
              loadWhisperStatus();
            }}
            className={`text-xs px-2.5 py-1.5 flex items-center gap-1.5 rounded-[5px] border transition-colors ${
              showWhisper || isWhisperRunning
                ? "bg-[var(--accent)] text-[var(--accent-fg)] border-[var(--accent)]"
                : "mono-btn-secondary"
            }`}
          >
            <Cpu className="w-3.5 h-3.5" />
            <span>whisper.cpp</span>
          </button>
          {(["txt", "md", "json"] as const).map((fmt) => (
            <button
              key={fmt}
              type="button"
              onClick={() => handleExportTranscripts(fmt)}
              className="mono-btn-secondary text-xs px-2.5 py-1.5 flex items-center gap-1"
            >
              <Download className="w-3.5 h-3.5" />
              <span>Экспорт .{fmt}</span>
            </button>
          ))}
        </div>
      </div>

      {/* Offline Whisper.cpp Panel */}
      {showWhisper && (
        <div className="mono-card p-4 space-y-3 text-xs">
          <div className="flex items-center justify-between gap-2 flex-wrap">
            <div className="font-semibold flex items-center gap-2">
              <Cpu className="w-4 h-4" />
              <span>Офлайн-расшифровка (whisper.cpp)</span>
            </div>
            <div className="flex items-center gap-2 flex-wrap">
              <span
                className={`px-2 py-0.5 rounded border text-[10px] ${
                  whisperStatus?.binaryFound
                    ? "border-[var(--accent)] text-[var(--text-primary)]"
                    : "border-[var(--border)] text-[var(--text-muted)]"
                }`}
              >
                {whisperStatus?.binaryFound ? "whisper-cli найден" : "whisper-cli не найден"}
              </span>
              <span className="px-2 py-0.5 rounded border border-[var(--border)] text-[10px] text-[var(--text-muted)]">
                {whisperStatus?.ffmpegFound
                  ? "ffmpeg найден (ogg/mp3)"
                  : "без ffmpeg (встроенный декодер mp3/wav)"}
              </span>
              <button
                type="button"
                onClick={handlePickWhisperBinary}
                className="mono-btn-secondary px-2 py-1 text-[11px] flex items-center gap-1"
              >
                <FolderOpen className="w-3 h-3" />
                <span>Указать whisper-cli</span>
              </button>
              <button
                type="button"
                onClick={() =>
                  api
                    .openExternalUrl("https://github.com/ggml-org/whisper.cpp/releases")
                    .catch(() => {})
                }
                className="mono-btn-secondary px-2 py-1 text-[11px] flex items-center gap-1"
              >
                <ExternalLink className="w-3 h-3" />
                <span>Скачать whisper.cpp</span>
              </button>
            </div>
          </div>

          <div className="flex items-center gap-2.5 flex-wrap">
            <select
              value={settings.whisperModel}
              onChange={(e) =>
                handleUpdateWhisperSettings({ whisperModel: e.target.value })
              }
              className="mono-input px-2.5 py-1.5 text-xs"
            >
              {(whisperStatus?.models ?? [
                { id: "tiny", label: "Tiny (~75 МБ)", installed: false, approxMb: 75 },
                { id: "base", label: "Base (~142 МБ)", installed: false, approxMb: 142 },
                { id: "small", label: "Small (~466 МБ)", installed: false, approxMb: 466 },
                { id: "medium-q5_0", label: "Medium Q5_0 (~539 МБ)", installed: false, approxMb: 539 },
              ]).map((m) => (
                <option key={m.id} value={m.id}>
                  {m.label} {m.installed ? "✓" : `(${m.approxMb} МБ)`}
                </option>
              ))}
            </select>

            <select
              value={settings.whisperLanguage}
              onChange={(e) =>
                handleUpdateWhisperSettings({ whisperLanguage: e.target.value })
              }
              className="mono-input px-2.5 py-1.5 text-xs"
            >
              <option value="ru">Язык: Русский</option>
              <option value="auto">Язык: Авто</option>
              <option value="en">Язык: English</option>
            </select>

            {!activeModelInfo?.installed && (
              <button
                type="button"
                disabled={downloadingModel}
                onClick={handleDownloadModel}
                className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5"
              >
                <RefreshCw
                  className={`w-3.5 h-3.5 ${downloadingModel ? "animate-spin" : ""}`}
                />
                <span>
                  {downloadingModel
                    ? `Скачивание ${formatBytes(modelDownloadProg?.downloadedBytes ?? 0)}${
                        modelDownloadProg?.totalBytes
                          ? ` / ${formatBytes(modelDownloadProg.totalBytes)}`
                          : ""
                      }`
                    : "Скачать модель GGML"}
                </span>
              </button>
            )}

            {!isWhisperRunning ? (
              <button
                type="button"
                disabled={
                  !whisperStatus?.binaryFound ||
                  !activeModelInfo?.installed ||
                  untranscribedDownloadedCount === 0
                }
                onClick={() => handleTranscribe()}
                className="mono-btn-primary px-3 py-1.5 text-xs flex items-center gap-1.5 ml-auto"
              >
                <Play className="w-3.5 h-3.5" />
                <span>Расшифровать без текста ({untranscribedDownloadedCount})</span>
              </button>
            ) : (
              <button
                type="button"
                onClick={() => api.whisperTranscribeStop().catch(() => {})}
                className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5 ml-auto"
              >
                <CircleStop className="w-3.5 h-3.5" />
                <span>Остановить</span>
              </button>
            )}
          </div>

          {whisperProgress && whisperProgress.total > 0 && (
            <div className="mono-elevated p-2.5 space-y-1.5">
              <div className="flex items-center justify-between text-[11px] font-mono-num">
                <span>
                  Распознано: {whisperProgress.completed} / {whisperProgress.total}
                  {whisperProgress.failed > 0 ? ` · ошибок: ${whisperProgress.failed}` : ""}
                </span>
                <span>{whisperProgress.state}</span>
              </div>
              <div className="h-1.5 rounded bg-[var(--bg)] overflow-hidden">
                <div
                  className="h-full bg-[var(--accent)] transition-all"
                  style={{
                    width: `${Math.min(
                      100,
                      Math.round(
                        ((whisperProgress.completed + whisperProgress.failed) /
                          whisperProgress.total) *
                          100
                      )
                    )}%`,
                  }}
                />
              </div>
              {whisperProgress.lastError && (
                <div className="text-[11px] text-[var(--text-muted)]">
                  Последняя ошибка: {whisperProgress.lastError}
                </div>
              )}
            </div>
          )}
        </div>
      )}

      {/* Filters */}
      <div className="mono-card p-3 flex items-center gap-2.5 flex-wrap">
        <div className="relative flex-1 min-w-[220px]">
          <Search className="w-3.5 h-3.5 text-[var(--text-muted)] absolute left-2.5 top-2.5" />
          <input
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && loadVoice()}
            placeholder="Поиск по тексту расшифровки..."
            className="mono-input w-full pl-8 pr-3 py-1.5 text-xs"
          />
        </div>

        <select
          value={peerId ?? ""}
          onChange={(e) => setPeerId(e.target.value ? Number(e.target.value) : null)}
          className="mono-input px-2.5 py-1.5 text-xs"
        >
          <option value="">Все диалоги</option>
          {peers.map((p) => (
            <option key={p.peerId} value={p.peerId}>
              {p.title}
            </option>
          ))}
        </select>

        <select
          value={transcriptFilter}
          onChange={(e) => setTranscriptFilter(e.target.value)}
          className="mono-input px-2.5 py-1.5 text-xs"
        >
          <option value="all">Все голосовые</option>
          <option value="with_transcript">Только с расшифровкой</option>
          <option value="without_transcript">Без расшифровки</option>
        </select>

        <button type="button" onClick={loadVoice} className="mono-btn-primary text-xs px-3 py-1.5">
          Применить
        </button>
      </div>

      {notice && (
        <div className="mono-card px-3.5 py-2 text-xs flex items-center justify-between">
          <span>{notice}</span>
          <button type="button" onClick={() => setNotice(null)}>
            ✕
          </button>
        </div>
      )}

      {/* Voice List */}
      <div className="flex-1 overflow-y-auto space-y-2.5 pr-1">
        {loading ? (
          <div className="text-xs text-[var(--text-muted)] p-4">Загрузка голосовых сообщений...</div>
        ) : items.length === 0 ? (
          <div className="mono-card p-8 text-center text-xs text-[var(--text-muted)]">
            Голосовые сообщения не найдены.
          </div>
        ) : (
          items.map((item) => {
            const hasTranscript = Boolean(item.transcript && item.transcript.trim());
            const canTranscribe =
              !hasTranscript &&
              Boolean(item.localPath) &&
              item.downloadStatus === "downloaded" &&
              !isWhisperRunning;
            return (
              <div key={item.attachmentId} className="mono-card p-3.5 space-y-2">
                <div className="flex items-center justify-between gap-2 text-[11px] text-[var(--text-muted)] flex-wrap">
                  <span>
                    <strong className="text-[var(--text-primary)]">{item.senderName}</strong> ·{" "}
                    {item.peerTitle}
                  </span>
                  <div className="flex items-center gap-2 font-mono-num">
                    {canTranscribe && (
                      <button
                        type="button"
                        onClick={() => handleTranscribe([item.attachmentId])}
                        className="mono-btn-secondary px-2 py-0.5 text-[10px] flex items-center gap-1"
                      >
                        <Cpu className="w-3 h-3" />
                        <span>Расшифровать</span>
                      </button>
                    )}
                    <span>
                      {hasTranscript
                        ? item.transcriptState === "local_whisper"
                          ? "whisper.cpp"
                          : "Расшифровано"
                        : "Без расшифровки"}{" "}
                      · {formatTimestamp(item.date)}
                    </span>
                  </div>
                </div>
                <VoicePlayer
                  compact
                  track={{
                    attachmentId: item.attachmentId,
                    localPath: item.localPath,
                    durationSec: item.durationSec,
                    waveformJson: item.waveformJson,
                    transcript: item.transcript,
                    transcriptState: item.transcriptState,
                  }}
                />
              </div>
            );
          })
        )}
      </div>
    </div>
  );
};
