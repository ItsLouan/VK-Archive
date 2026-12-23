import React, { useEffect, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  CheckCircle2,
  ClipboardPaste,
  Clock,
  Database,
  Download,
  ExternalLink,
  FolderOpen,
  Heart,
  KeyRound,
  LogOut,
  Palette,
  Plug,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
} from "lucide-react";
import pkg from "../../package.json";
import { api } from "../api/tauri";
import type {
  AppSettings,
  AuthBridgeSessionDto,
  AuthStatusDto,
  AutoSyncStatusDto,
  DownloadedUpdateDto,
  IntegrityProgressEvent,
  IntegrityReportDto,
  UpdateInfoDto,
} from "../types/archive";
import { formatBytes, formatError, formatTimestamp } from "../utils/format";
import { THEME_PRESETS, type ThemeId } from "../utils/themes";

const INSTALL_KIND_LABELS: Record<string, string> = {
  setup: "Установщик Windows",
  portable: "Portable",
  dmg: "Образ macOS",
  appimage: "Linux AppImage",
  deb: "Пакет Linux .deb",
};

interface SettingsViewProps {
  auth: AuthStatusDto | null;
  settings: AppSettings;
  onAuthChange: (a: AuthStatusDto) => void;
  onSettingsChange: (s: AppSettings) => void;
  updateInfo?: UpdateInfoDto | null;
  onUpdateInfoChange?: (u: UpdateInfoDto) => void;
}

export const SettingsView: React.FC<SettingsViewProps> = ({
  auth,
  settings,
  onAuthChange,
  onSettingsChange,
  updateInfo = null,
  onUpdateInfoChange,
}) => {
  const [tokenInput, setTokenInput] = useState("");
  const [rememberToken, setRememberToken] = useState(settings.rememberToken);
  const [busy, setBusy] = useState(false);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [awaitingToken, setAwaitingToken] = useState(false);
  const [bridgeSession, setBridgeSession] = useState<AuthBridgeSessionDto | null>(null);
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [downloadingUpdate, setDownloadingUpdate] = useState(false);
  const [downloadedUpdate, setDownloadedUpdate] = useState<DownloadedUpdateDto | null>(null);
  const [updateMsg, setUpdateMsg] = useState<string | null>(null);

  // Archive integrity state
  const [verifyHashes, setVerifyHashes] = useState(false);
  const [checkingIntegrity, setCheckingIntegrity] = useState(false);
  const [integrityProgress, setIntegrityProgress] = useState<IntegrityProgressEvent | null>(
    null
  );
  const [integrityReport, setIntegrityReport] = useState<IntegrityReportDto | null>(null);
  const [selectedIssues, setSelectedIssues] = useState<Set<string>>(new Set());
  const [integrityMsg, setIntegrityMsg] = useState<string | null>(null);
  const [repairingIntegrity, setRepairingIntegrity] = useState(false);

  // Auto-sync status
  const [autoSyncStatus, setAutoSyncStatus] = useState<AutoSyncStatusDto | null>(null);
  const [triggeringAutoSync, setTriggeringAutoSync] = useState(false);

  useEffect(() => {
    setRememberToken(settings.rememberToken);
  }, [settings.rememberToken]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    let unlistenAutoSync: (() => void) | null = null;
    api.onIntegrityProgress((ev) => setIntegrityProgress(ev)).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    api.autosyncGetStatus().then((st) => {
      if (!disposed) setAutoSyncStatus(st);
    }).catch(() => {});
    api.onAutoSyncStatus((ev) => setAutoSyncStatus(ev)).then((fn) => {
      if (disposed) fn();
      else unlistenAutoSync = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
      unlistenAutoSync?.();
    };
  }, []);

  useEffect(() => {
    if (auth?.authenticated && bridgeSession) {
      setBridgeSession(null);
    }
  }, [auth?.authenticated, bridgeSession]);

  useEffect(() => {
    if (!awaitingToken) return;
    const timer = window.setTimeout(() => setAwaitingToken(false), 180_000);

    const onFocus = async () => {
      try {
        const clip = (await navigator.clipboard.readText()).trim();
        if (!clip.includes("access_token=")) return;
        setAwaitingToken(false);
        const ok = await handleTokenLogin(clip);
        if (ok) {
          try {
            await navigator.clipboard.writeText("");
          } catch {
            // ignore clipboard write restrictions
          }
        }
      } catch {
        // ignore clipboard permission errors on focus
      }
    };

    window.addEventListener("focus", onFocus);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("focus", onFocus);
    };
  }, [awaitingToken]);

  const handleTokenLogin = async (rawVal?: string): Promise<boolean> => {
    const val = (rawVal ?? tokenInput).trim();
    if (!val) return false;
    setBusy(true);
    setStatusMsg(null);
    try {
      const next = await api.authLoginToken(val, rememberToken);
      onAuthChange(next);
      onSettingsChange({ ...settings, rememberToken });
      setTokenInput("");
      setStatusMsg(
        next.capabilities.canReadMessages
          ? "Вход выполнен. Доступ к диалогам подтверждён."
          : "Вход выполнен, но токен не имеет прав на личные сообщения (см. диагностику ниже)."
      );
      return true;
    } catch (e) {
      setStatusMsg(formatError(e));
      return false;
    } finally {
      setBusy(false);
    }
  };

  const handlePasteFromClipboard = async () => {
    setStatusMsg(null);
    try {
      const clip = (await navigator.clipboard.readText()).trim();
      if (!clip) {
        setStatusMsg("Буфер обмена пуст.");
        return;
      }
      const ok = await handleTokenLogin(clip);
      if (ok) {
        // Clear clipboard after extracting token so sensitive data does not linger
        try {
          await navigator.clipboard.writeText("");
        } catch {
          // ignore clipboard write restrictions
        }
      }
    } catch {
      setStatusMsg("Не удалось прочитать буфер обмена. Вставьте токен вручную в поле ниже.");
    }
  };

  const handleRecheckPermissions = async () => {
    setBusy(true);
    setStatusMsg(null);
    try {
      const next = await api.authCheckPermissions();
      onAuthChange(next);
      setStatusMsg(
        next.capabilities.canReadMessages
          ? "Права подтверждены: чтение диалогов и вложений доступно."
          : "Токен активен, но доступ к диалогам ограничен."
      );
    } catch (e) {
      setStatusMsg(formatError(e));
    } finally {
      setBusy(false);
    }
  };

  const handleOpenExternal = (url: string) => {
    if (url.startsWith("https://vkhost.github.io")) {
      setAwaitingToken(true);
    }
    api.openExternalUrl(url).catch((e) => setStatusMsg(formatError(e)));
  };

  const handleStartBridge = async () => {
    setStatusMsg(null);
    try {
      const sess = await api.authStartBrowserBridge(rememberToken);
      setBridgeSession(sess);
    } catch (e) {
      setStatusMsg(formatError(e));
    }
  };

  const handleStopBridge = async () => {
    setBridgeSession(null);
    try {
      await api.authStopBrowserBridge();
    } catch {
      // ignore
    }
  };

  const handleCheckUpdates = async () => {
    setCheckingUpdate(true);
    setUpdateMsg(null);
    try {
      const info = await api.updateCheck();
      onUpdateInfoChange?.(info);
      setUpdateMsg(
        info.updateAvailable
          ? `Доступна новая версия v${info.latestVersion}.`
          : `Установлена актуальная версия v${info.currentVersion}.`
      );
    } catch (e) {
      setUpdateMsg(formatError(e));
    } finally {
      setCheckingUpdate(false);
    }
  };

  const handleDownloadUpdate = async () => {
    if (!updateInfo?.assetUrl || !updateInfo.assetName) return;
    setDownloadingUpdate(true);
    setUpdateMsg(null);
    try {
      const res = await api.updateDownloadAndVerify(
        updateInfo.assetUrl,
        updateInfo.assetName,
        updateInfo.sha256sumsUrl
      );
      setDownloadedUpdate(res);
      setUpdateMsg(
        res.verified
          ? `Файл ${res.fileName} скачан и проверен по SHA-256.`
          : `Файл ${res.fileName} скачан (SHA-256: ${res.sha256.slice(0, 12)}...).`
      );
    } catch (e) {
      setUpdateMsg(formatError(e));
    } finally {
      setDownloadingUpdate(false);
    }
  };

  const handleLaunchUpdate = async () => {
    if (!downloadedUpdate) return;
    try {
      await api.updateLaunchInstaller(downloadedUpdate.filePath);
    } catch (e) {
      setUpdateMsg(formatError(e));
    }
  };

  const issueKey = (sourceKind: string, recordId: number) =>
    `${sourceKind}:${recordId}`;

  const handleRunIntegrityCheck = async () => {
    setCheckingIntegrity(true);
    setIntegrityMsg(null);
    setIntegrityProgress(null);
    try {
      const report = await api.archiveVerifyIntegrity(verifyHashes);
      setIntegrityReport(report);
      const selectable = report.issues
        .filter((i) => i.issueKind !== "missing_preview" && i.hasUrl)
        .map((i) => issueKey(i.sourceKind, i.recordId));
      setSelectedIssues(new Set(selectable));
      if (report.missingCount === 0 && report.hashMismatchCount === 0 && report.dbOk) {
        setIntegrityMsg(
          `Архив в порядке: проверено ${report.checkedFiles} файлов, повреждений нет.`
        );
      }
    } catch (e) {
      setIntegrityMsg(formatError(e));
    } finally {
      setCheckingIntegrity(false);
    }
  };

  const toggleIntegrityIssue = (key: string) => {
    setSelectedIssues((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const getSelectedRepairItems = () => {
    if (!integrityReport) return [];
    const seen = new Set<string>();
    const items: { sourceKind: string; recordId: number }[] = [];
    for (const issue of integrityReport.issues) {
      if (issue.issueKind === "missing_preview") continue;
      const k = issueKey(issue.sourceKind, issue.recordId);
      if (selectedIssues.has(k) && !seen.has(k)) {
        seen.add(k);
        items.push({ sourceKind: issue.sourceKind, recordId: issue.recordId });
      }
    }
    return items;
  };

  const handleResetIntegritySelected = async () => {
    const items = getSelectedRepairItems();
    if (items.length === 0) return;
    setRepairingIntegrity(true);
    setIntegrityMsg(null);
    try {
      const res = await api.archiveResetIntegrityItems(items);
      setIntegrityMsg(
        `Сброшен статус для ${res.resetCount} записей — они будут докачаны при следующей синхронизации.`
      );
      await handleRunIntegrityCheck();
    } catch (e) {
      setIntegrityMsg(formatError(e));
    } finally {
      setRepairingIntegrity(false);
    }
  };

  const handleRepairIntegritySelected = async () => {
    const items = getSelectedRepairItems();
    if (items.length === 0) return;
    setRepairingIntegrity(true);
    setIntegrityMsg(null);
    try {
      await api.syncRepairMissing(items);
      setIntegrityMsg(
        `Запущена докачка ${items.length} отсутствующих файлов. Следите за прогрессом в журнале загрузок.`
      );
    } catch (e) {
      setIntegrityMsg(formatError(e));
    } finally {
      setRepairingIntegrity(false);
    }
  };

  const handleLogout = async () => {
    setBusy(true);
    try {
      const next = await api.authLogout();
      onAuthChange(next);
      setRememberToken(false);
      onSettingsChange({ ...settings, rememberToken: false });
      setStatusMsg("Сессия завершена, токен удалён из хранилища учётных данных ОС.");
    } catch (e) {
      setStatusMsg(formatError(e));
    } finally {
      setBusy(false);
    }
  };

  const handlePickArchiveRoot = async () => {
    const dir = await openDialog({ directory: true, multiple: false });
    if (dir && typeof dir === "string") {
      try {
        const updated = await api.settingsUpdate({ ...settings, archiveRoot: dir });
        onSettingsChange(updated);
        setStatusMsg("Каталог архива обновлён.");
      } catch (e) {
        setStatusMsg(formatError(e));
      }
    }
  };

  const handleUpdateLimits = async (patch: Partial<AppSettings>) => {
    const optimistic = { ...settings, ...patch };
    onSettingsChange(optimistic);
    try {
      const updated = await api.settingsUpdate(optimistic);
      onSettingsChange(updated);
    } catch (e) {
      if (typeof window !== "undefined" && "__TAURI_INTERNALS__" in window) {
        setStatusMsg(formatError(e));
      }
    }
  };

  return (
    <div className="flex-1 overflow-y-auto p-6 max-w-3xl space-y-5">
      <div>
        <h1 className="text-lg font-semibold m-0">Настройки</h1>
        <p className="text-xs text-[var(--text-secondary)] m-0 mt-1">
          Аккаунт, папка хранения, оформление и обновления
        </p>
      </div>

      {statusMsg && <div className="mono-card px-3.5 py-2.5 text-xs">{statusMsg}</div>}

      {/* Auth Section & Token Setup Wizard */}
      <div className="mono-card p-5 space-y-4">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2 text-xs font-semibold uppercase tracking-wider">
            <ShieldCheck className="w-4 h-4" />
            <span>Аккаунт ВКонтакте</span>
          </div>
          {auth?.authenticated && (
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={handleRecheckPermissions}
                disabled={busy}
                className="mono-btn-secondary px-2.5 py-1 text-xs flex items-center gap-1.5"
              >
                <RefreshCw className="w-3 h-3" />
                <span>Проверить права</span>
              </button>
              <button
                type="button"
                onClick={handleLogout}
                disabled={busy}
                className="mono-btn-secondary px-2.5 py-1 text-xs flex items-center gap-1.5"
              >
                <LogOut className="w-3.5 h-3.5" />
                <span>Выйти и забыть токен</span>
              </button>
            </div>
          )}
        </div>

        {auth?.authenticated && (
          <div className="mono-elevated p-3 space-y-2 text-xs">
            <div className="flex items-center justify-between gap-2">
              <div>
                <div className="font-medium">{auth.fullName || `id${auth.userId}`}</div>
                <div className="text-[11px] text-[var(--text-muted)]">
                  {auth.persistedInKeychain
                    ? "Токен сохранён в системном хранилище"
                    : "Токен действует до закрытия программы"}
                </div>
              </div>
              <div className="flex items-center gap-1.5 font-mono-num text-[10px]">
                <span className="px-2 py-0.5 border border-[var(--border)] rounded">
                  Профиль: OK
                </span>
                <span
                  className={`px-2 py-0.5 border rounded ${
                    auth.capabilities.canReadMessages
                      ? "border-[var(--accent)] text-[var(--text-primary)]"
                      : "border-[var(--border-strong)] text-[var(--text-muted)]"
                  }`}
                >
                  Диалоги: {auth.capabilities.canReadMessages ? "OK" : "Нет доступа"}
                </span>
              </div>
            </div>
            {!auth.capabilities.canReadMessages && auth.capabilities.messagesDiagnostic && (
              <div className="flex items-start gap-2 pt-1 text-[11px] text-[var(--text-secondary)] border-t border-[var(--border)]">
                <ShieldAlert className="w-3.5 h-3.5 shrink-0 mt-0.5" />
                <span>{auth.capabilities.messagesDiagnostic}</span>
              </div>
            )}
          </div>
        )}

        {/* Step-by-step Token Guide */}
        <div className="mono-elevated p-3.5 space-y-2.5 text-xs text-[var(--text-secondary)]">
          <div className="flex items-center justify-between gap-2 flex-wrap">
            <div className="font-semibold text-[var(--text-primary)]">
              Вход по токену
            </div>
            <button
              type="button"
              onClick={() => handleOpenExternal("https://vkhost.github.io/")}
              className="mono-btn-secondary px-2.5 py-1 text-[11px] flex items-center gap-1.5"
            >
              <ExternalLink className="w-3 h-3" />
              <span>Открыть vkhost.github.io</span>
            </button>
          </div>
          <ol className="list-decimal pl-5 space-y-1 m-0 text-[11px] leading-relaxed">
            <li>
              Откройте в браузере{" "}
              <code className="font-mono-num text-[var(--text-primary)]">
                https://vkhost.github.io/
              </code>{" "}
              (кнопка выше).
            </li>
            <li>
              Нажмите кнопку <strong className="text-[var(--text-primary)]">vk.com</strong> и
              подтвердите доступ (<strong className="text-[var(--text-primary)]">«Разрешить»</strong>).
            </li>
            <li>
              После перенаправления скопируйте{" "}
              <strong className="text-[var(--text-primary)]">всю адресную строку</strong> браузера (
              <code className="font-mono-num">
                https://oauth.vk.com/blank.html#access_token=...
              </code>
              ).
            </li>
            <li>
              Нажмите <strong className="text-[var(--text-primary)]">«Из буфера»</strong> (или
              вставьте ссылку ниже и нажмите «Войти») — приложение извлечёт токен, проверит доступ
              к диалогам и очистит буфер обмена.
            </li>
          </ol>
          <p className="m-0 text-[11px] text-[var(--text-muted)]">
            Для работы без токена используйте вкладку «Импорт ZIP» с официальным архивом ВКонтакте.
          </p>
        </div>

        <div className="space-y-2.5">
          <div className="flex items-center gap-2">
            <input
              type="password"
              value={tokenInput}
              onChange={(e) => setTokenInput(e.target.value)}
              placeholder="Вставьте access_token или URL после авторизации"
              autoComplete="off"
              className="mono-input flex-1 px-3 py-1.5 text-xs font-mono-num"
            />
            <button
              type="button"
              onClick={handlePasteFromClipboard}
              disabled={busy}
              className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
              title="Вставить токен из буфера, проверить вход и очистить буфер"
            >
              <ClipboardPaste className="w-3.5 h-3.5" />
              <span>Из буфера</span>
            </button>
            <button
              type="button"
              onClick={() => handleTokenLogin()}
              disabled={busy || !tokenInput.trim()}
              className="mono-btn-primary px-3.5 py-1.5 text-xs flex items-center gap-1.5 shrink-0"
            >
              <KeyRound className="w-3.5 h-3.5" />
              <span>Войти</span>
            </button>
          </div>
          <label className="flex items-center gap-2 text-xs text-[var(--text-secondary)] cursor-pointer">
            <input
              type="checkbox"
              checked={rememberToken}
              onChange={(e) => setRememberToken(e.target.checked)}
            />
            <span>Запомнить вход на этом компьютере</span>
          </label>
          {awaitingToken && (
            <div className="text-[11px] text-[var(--text-muted)]">
              Ожидаю возврата в окно приложения с токеном в буфере обмена...
            </div>
          )}
        </div>

        {/* Optional Browser Extension Bridge */}
        <div className="border-t border-[var(--border)] pt-3 space-y-2">
          <div className="flex items-center justify-between gap-2 flex-wrap">
            <span className="text-[11px] text-[var(--text-secondary)] flex items-center gap-1.5">
              <Plug className="w-3.5 h-3.5" />
              <span>Передача токена через расширение браузера</span>
            </span>
            {bridgeSession ? (
              <button
                type="button"
                onClick={handleStopBridge}
                className="mono-btn-secondary px-2.5 py-1 text-[11px]"
              >
                Отменить
              </button>
            ) : (
              <button
                type="button"
                onClick={handleStartBridge}
                className="mono-btn-secondary px-2.5 py-1 text-[11px]"
              >
                Подключить расширение
              </button>
            )}
          </div>
          {bridgeSession && (
            <div className="mono-elevated p-2.5 flex items-center justify-between gap-2 text-[11px]">
              <span className="font-mono-num truncate">
                Код: {bridgeSession.port}:{bridgeSession.nonce}
              </span>
              <button
                type="button"
                onClick={() =>
                  navigator.clipboard
                    .writeText(`${bridgeSession.port}:${bridgeSession.nonce}`)
                    .catch(() => {})
                }
                className="mono-btn-secondary px-2 py-0.5 text-[10px] shrink-0"
              >
                Копировать код
              </button>
            </div>
          )}
        </div>
      </div>

      {/* Archive Storage */}
      <div className="mono-card p-5 space-y-3">
        <div className="text-xs font-semibold uppercase tracking-wider">Папка архива</div>
        <div className="flex items-center gap-2">
          <input
            type="text"
            readOnly
            value={settings.archiveRoot}
            className="mono-input flex-1 px-3 py-1.5 text-xs font-mono-num text-[var(--text-secondary)]"
          />
          <button
            type="button"
            onClick={handlePickArchiveRoot}
            className="mono-btn-secondary px-3 py-1.5 text-xs"
          >
            Изменить папку
          </button>
          <button
            type="button"
            onClick={() => api.archiveOpenFolder()}
            className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5"
          >
            <FolderOpen className="w-3.5 h-3.5" />
            <span>Открыть</span>
          </button>
        </div>
      </div>

      {/* Theme Presets */}
      <div className="mono-card p-5 space-y-3">
        <div className="flex items-center gap-2 text-xs font-semibold uppercase tracking-wider">
          <Palette className="w-4 h-4" />
          <span>Оформление</span>
        </div>
        <div className="grid grid-cols-2 gap-2">
          {THEME_PRESETS.map((preset) => {
            const active = settings.theme === preset.id;
            return (
              <button
                key={preset.id}
                type="button"
                onClick={() => handleUpdateLimits({ theme: preset.id as ThemeId })}
                className={`p-2.5 rounded-[5px] border text-left transition-colors flex items-center justify-between gap-2 ${
                  active
                    ? "border-[var(--accent)] bg-[var(--elevated)]"
                    : "border-[var(--border)] bg-[var(--bg)] hover:border-[var(--border-strong)]"
                }`}
              >
                <span className="text-xs font-medium truncate">{preset.name}</span>
                <span className="flex items-center gap-1 shrink-0">
                  {preset.preview.map((col, idx) => (
                    <span
                      key={idx}
                      className="w-2.5 h-2.5 rounded-full border border-[var(--border-strong)]"
                      style={{ backgroundColor: col }}
                    />
                  ))}
                </span>
              </button>
            );
          })}
        </div>
      </div>

      {/* Engine Limits & HEIC */}
      <div className="mono-card p-5 space-y-4">
        <div className="text-xs font-semibold uppercase tracking-wider">
          Загрузка и файлы
        </div>
        <div className="grid grid-cols-2 gap-4 text-xs">
          <div className="space-y-1">
            <label className="text-[var(--text-secondary)] block">Потоки загрузки (1–8)</label>
            <input
              type="number"
              min={1}
              max={8}
              value={settings.downloadWorkers}
              onChange={(e) =>
                handleUpdateLimits({ downloadWorkers: Number(e.target.value) || 4 })
              }
              className="mono-input w-full px-2.5 py-1.5 font-mono-num"
            />
          </div>
          <div className="space-y-1">
            <label className="text-[var(--text-secondary)] block">Макс. размер файла (МБ)</label>
            <input
              type="number"
              min={10}
              max={4096}
              value={settings.maxFileSizeMb}
              onChange={(e) =>
                handleUpdateLimits({ maxFileSizeMb: Number(e.target.value) || 500 })
              }
              className="mono-input w-full px-2.5 py-1.5 font-mono-num"
            />
          </div>
        </div>

        <div className="border-t border-[var(--border)] pt-3 space-y-2">
          <label className="flex items-center gap-2 text-xs text-[var(--text-secondary)] cursor-pointer">
            <input
              type="checkbox"
              checked={settings.convertHeicToJpg}
              onChange={(e) => handleUpdateLimits({ convertHeicToJpg: e.target.checked })}
            />
            <span>Конвертировать фото HEIC в JPG</span>
          </label>
          {settings.convertHeicToJpg && (
            <label className="flex items-center gap-2 text-xs text-[var(--text-muted)] cursor-pointer pl-5">
              <input
                type="checkbox"
                checked={settings.keepOriginalHeic}
                onChange={(e) => handleUpdateLimits({ keepOriginalHeic: e.target.checked })}
              />
              <span>Оставлять исходный файл .heic</span>
            </label>
          )}
        </div>
      </div>

      {/* Background Mode & Auto-Sync */}
      <div className="mono-card p-5 space-y-3.5">
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="flex items-center gap-2 text-xs font-semibold uppercase tracking-wider">
            <Clock className="w-4 h-4" />
            <span>Фоновый режим и автосинхронизация</span>
          </div>
          <button
            type="button"
            disabled={triggeringAutoSync || !auth?.authenticated}
            onClick={async () => {
              setTriggeringAutoSync(true);
              try {
                const st = await api.autosyncTriggerNow();
                setAutoSyncStatus(st);
              } catch (e) {
                setStatusMsg(formatError(e));
              } finally {
                setTriggeringAutoSync(false);
              }
            }}
            className="mono-btn-secondary px-2.5 py-1 text-[11px] flex items-center gap-1.5"
          >
            <RefreshCw className={`w-3 h-3 ${triggeringAutoSync ? "animate-spin" : ""}`} />
            <span>Досинхронизировать сейчас</span>
          </button>
        </div>

        <label className="flex items-center gap-2 text-xs text-[var(--text-secondary)] cursor-pointer">
          <input
            type="checkbox"
            checked={settings.minimizeToTray}
            onChange={(e) => handleUpdateLimits({ minimizeToTray: e.target.checked })}
          />
          <span>Сворачивать в системный трей при закрытии окна</span>
        </label>

        <div className="border-t border-[var(--border)] pt-3 space-y-2.5">
          <label className="flex items-center gap-2 text-xs text-[var(--text-secondary)] cursor-pointer">
            <input
              type="checkbox"
              checked={settings.autoSyncEnabled}
              onChange={(e) => handleUpdateLimits({ autoSyncEnabled: e.target.checked })}
            />
            <span>Автоматически досинхронизировать сохранённые диалоги по расписанию</span>
          </label>

          {settings.autoSyncEnabled && (
            <div className="pl-5 space-y-2.5 text-xs">
              <div className="flex items-center gap-2.5">
                <span className="text-[var(--text-muted)]">Интервал:</span>
                <select
                  value={settings.autoSyncIntervalMin}
                  onChange={(e) =>
                    handleUpdateLimits({ autoSyncIntervalMin: Number(e.target.value) || 60 })
                  }
                  className="mono-input px-2.5 py-1 text-xs"
                >
                  <option value={15}>Каждые 15 минут</option>
                  <option value={30}>Каждые 30 минут</option>
                  <option value={60}>Каждый час</option>
                  <option value={180}>Каждые 3 часа</option>
                  <option value={360}>Каждые 6 часов</option>
                  <option value={1440}>Раз в сутки</option>
                </select>
              </div>
              <label className="flex items-center gap-2 text-[var(--text-muted)] cursor-pointer">
                <input
                  type="checkbox"
                  checked={settings.autoSyncIncludeAlbums}
                  onChange={(e) =>
                    handleUpdateLimits({ autoSyncIncludeAlbums: e.target.checked })
                  }
                />
                <span>Также обновлять сохранённые фотоальбомы</span>
              </label>
            </div>
          )}

          {autoSyncStatus && (
            <div className="mono-elevated px-3 py-2 text-[11px] text-[var(--text-secondary)] space-y-0.5 font-mono-num">
              {autoSyncStatus.lastRunAt && (
                <div>Последний запуск: {formatTimestamp(autoSyncStatus.lastRunAt)}</div>
              )}
              {autoSyncStatus.nextRunAt && settings.autoSyncEnabled && (
                <div>Следующий запуск: {formatTimestamp(autoSyncStatus.nextRunAt)}</div>
              )}
              {autoSyncStatus.lastResult && <div>Статус: {autoSyncStatus.lastResult}</div>}
            </div>
          )}
        </div>
      </div>

      {/* Archive Integrity Verification */}
      <div className="mono-card p-5 space-y-3">
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="flex items-center gap-2 text-xs font-semibold uppercase tracking-wider">
            <Database className="w-4 h-4" />
            <span>Целостность архива</span>
          </div>
          <button
            type="button"
            onClick={handleRunIntegrityCheck}
            disabled={checkingIntegrity}
            className="mono-btn-secondary px-2.5 py-1 text-[11px] flex items-center gap-1.5"
          >
            <RefreshCw className={`w-3 h-3 ${checkingIntegrity ? "animate-spin" : ""}`} />
            <span>{checkingIntegrity ? "Проверка..." : "Проверить архив"}</span>
          </button>
        </div>

        <label className="flex items-center gap-2 text-xs text-[var(--text-secondary)] cursor-pointer">
          <input
            type="checkbox"
            checked={verifyHashes}
            onChange={(e) => setVerifyHashes(e.target.checked)}
          />
          <span>Сверять контрольные суммы SHA-256 (дольше на больших архивах)</span>
        </label>

        {checkingIntegrity && integrityProgress && (
          <div className="mono-elevated p-3 space-y-1.5 text-xs">
            <div className="flex items-center justify-between text-[11px] text-[var(--text-secondary)]">
              <span>{integrityProgress.phase}</span>
              <span className="font-mono-num">
                {integrityProgress.checked} / {integrityProgress.total}
              </span>
            </div>
            <div className="h-1.5 rounded bg-[var(--bg)] overflow-hidden">
              <div
                className="h-full bg-[var(--accent)] transition-all"
                style={{
                  width: `${
                    integrityProgress.total > 0
                      ? Math.min(
                          100,
                          Math.round(
                            (integrityProgress.checked / integrityProgress.total) * 100
                          )
                        )
                      : 0
                  }%`,
                }}
              />
            </div>
          </div>
        )}

        {integrityMsg && (
          <div className="mono-elevated px-3 py-2 text-xs">{integrityMsg}</div>
        )}

        {integrityReport && (
          <div className="space-y-3 text-xs">
            <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
              <div className="mono-elevated p-2.5">
                <div className="text-[10px] text-[var(--text-muted)]">SQLite</div>
                <div className="font-semibold mt-0.5">
                  {integrityReport.dbOk ? "OK" : integrityReport.dbMessage}
                </div>
              </div>
              <div className="mono-elevated p-2.5">
                <div className="text-[10px] text-[var(--text-muted)]">Проверено</div>
                <div className="font-semibold font-mono-num mt-0.5">
                  {integrityReport.okFiles} / {integrityReport.checkedFiles}
                </div>
              </div>
              <div className="mono-elevated p-2.5">
                <div className="text-[10px] text-[var(--text-muted)]">
                  Пропало / повреждено
                </div>
                <div className="font-semibold font-mono-num mt-0.5">
                  {integrityReport.missingCount} / {integrityReport.hashMismatchCount}
                </div>
              </div>
              <div className="mono-elevated p-2.5">
                <div className="text-[10px] text-[var(--text-muted)]">
                  Неучтённые файлы
                </div>
                <div className="font-semibold font-mono-num mt-0.5">
                  {integrityReport.orphanCount} ({formatBytes(integrityReport.orphanBytes)})
                </div>
              </div>
            </div>

            {integrityReport.issues.length > 0 && (
              <div className="space-y-2">
                {integrityReport.issues.length >= 1000 && (
                  <div className="text-[11px] text-[var(--text-muted)]">
                    Показаны первые 1000 найденных проблем.
                  </div>
                )}
                <div className="flex items-center justify-between gap-2 flex-wrap">
                  <span className="text-[11px] text-[var(--text-secondary)]">
                    Выбрано для восстановления: {selectedIssues.size}
                  </span>
                  <div className="flex items-center gap-2 flex-wrap">
                    <button
                      type="button"
                      disabled={
                        repairingIntegrity ||
                        selectedIssues.size === 0 ||
                        !integrityReport.issues.some(
                          (i) =>
                            i.hasUrl &&
                            selectedIssues.has(issueKey(i.sourceKind, i.recordId))
                        )
                      }
                      onClick={handleRepairIntegritySelected}
                      className="mono-btn-primary px-2.5 py-1 text-[11px]"
                    >
                      Докачать выбранные
                    </button>
                    <button
                      type="button"
                      disabled={repairingIntegrity || selectedIssues.size === 0}
                      onClick={handleResetIntegritySelected}
                      className="mono-btn-secondary px-2.5 py-1 text-[11px]"
                    >
                      Сбросить статус в БД
                    </button>
                  </div>
                </div>
                <div className="max-h-56 overflow-y-auto space-y-1.5 pr-1">
                  {integrityReport.issues.map((issue, idx) => {
                    const key = issueKey(issue.sourceKind, issue.recordId);
                    const selectable = issue.issueKind !== "missing_preview";
                    const badge =
                      issue.issueKind === "hash_mismatch"
                        ? "Повреждён SHA-256"
                        : issue.issueKind === "missing_preview"
                          ? "Нет обложки"
                          : "Файл не найден";
                    return (
                      <label
                        key={`${key}-${idx}`}
                        className="mono-elevated px-3 py-2 flex items-start gap-2.5 cursor-pointer"
                      >
                        {selectable && (
                          <input
                            type="checkbox"
                            checked={selectedIssues.has(key)}
                            onChange={() => toggleIntegrityIssue(key)}
                            className="mt-0.5"
                          />
                        )}
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-2 flex-wrap">
                            <span className="px-1.5 py-0.5 text-[10px] border border-[var(--border)] rounded">
                              {badge}
                            </span>
                            {!issue.hasUrl && issue.issueKind !== "missing_preview" && (
                              <span className="px-1.5 py-0.5 text-[10px] border border-[var(--border)] rounded text-[var(--text-muted)]">
                                Нет прямой ссылки
                              </span>
                            )}
                            <span className="font-medium truncate">
                              {issue.containerTitle}
                            </span>
                            {issue.sizeBytes > 0 && (
                              <span className="text-[11px] text-[var(--text-muted)] font-mono-num">
                                {formatBytes(issue.sizeBytes)}
                              </span>
                            )}
                          </div>
                          <div className="text-[11px] text-[var(--text-muted)] font-mono-num truncate mt-0.5">
                            {issue.localPath}
                          </div>
                        </div>
                      </label>
                    );
                  })}
                </div>
              </div>
            )}
          </div>
        )}
      </div>

      {/* App Updates */}
      <div className="mono-card p-5 space-y-3">
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="flex items-center gap-2 text-xs font-semibold uppercase tracking-wider">
            <Download className="w-4 h-4" />
            <span>Обновления</span>
          </div>
          <button
            type="button"
            onClick={handleCheckUpdates}
            disabled={checkingUpdate}
            className="mono-btn-secondary px-2.5 py-1 text-[11px] flex items-center gap-1.5"
          >
            <RefreshCw className={`w-3 h-3 ${checkingUpdate ? "animate-spin" : ""}`} />
            <span>{checkingUpdate ? "Проверка..." : "Проверить обновления"}</span>
          </button>
        </div>

        <div className="flex items-center justify-between gap-2 flex-wrap text-xs">
          <span className="text-[var(--text-secondary)] font-mono-num">
            Текущая версия: v{pkg.version}
          </span>
          <label className="flex items-center gap-2 text-xs text-[var(--text-secondary)] cursor-pointer">
            <input
              type="checkbox"
              checked={settings.autoCheckUpdates}
              onChange={(e) => handleUpdateLimits({ autoCheckUpdates: e.target.checked })}
            />
            <span>Проверять обновления при запуске</span>
          </label>
        </div>

        {updateMsg && <div className="mono-elevated px-3 py-2 text-xs">{updateMsg}</div>}

        {updateInfo?.updateAvailable && (
          <div className="mono-elevated p-3.5 space-y-2.5 text-xs">
            <div className="flex items-center justify-between gap-2">
              <span className="font-semibold">
                Новая версия v{updateInfo.latestVersion} (
                {INSTALL_KIND_LABELS[updateInfo.installKind] ?? updateInfo.installKind})
              </span>
              <span className="font-mono-num text-[11px] text-[var(--text-muted)]">
                {updateInfo.assetName ?? "GitHub Releases"}
              </span>
            </div>
            {updateInfo.releaseNotes && (
              <p className="m-0 text-[11px] text-[var(--text-secondary)] whitespace-pre-line line-clamp-4">
                {updateInfo.releaseNotes}
              </p>
            )}
            <div className="flex items-center gap-2 flex-wrap">
              {updateInfo.assetUrl && updateInfo.assetName && !downloadedUpdate && (
                <button
                  type="button"
                  onClick={handleDownloadUpdate}
                  disabled={downloadingUpdate}
                  className="mono-btn-primary px-3 py-1.5 text-xs flex items-center gap-1.5"
                >
                  <Download className="w-3.5 h-3.5" />
                  <span>
                    {downloadingUpdate ? "Загрузка и проверка..." : "Скачать и проверить SHA-256"}
                  </span>
                </button>
              )}
              {downloadedUpdate && (
                <button
                  type="button"
                  onClick={handleLaunchUpdate}
                  className="mono-btn-primary px-3 py-1.5 text-xs flex items-center gap-1.5"
                >
                  <CheckCircle2 className="w-3.5 h-3.5" />
                  <span>
                    {["setup", "dmg", "deb"].includes(downloadedUpdate.installKind)
                      ? "Запустить установщик"
                      : "Открыть папку с файлом"}
                  </span>
                </button>
              )}
              <button
                type="button"
                onClick={() =>
                  handleOpenExternal("https://github.com/ItsLouan/VK-Archive/releases")
                }
                className="mono-btn-secondary px-3 py-1.5 text-xs flex items-center gap-1.5"
              >
                <ExternalLink className="w-3.5 h-3.5" />
                <span>Страница релиза</span>
              </button>
            </div>
          </div>
        )}
      </div>

      {/* About & Usage */}
      <div className="mono-card p-5 space-y-3">
        <div className="flex items-center justify-between gap-2 flex-wrap">
          <div className="text-xs font-semibold uppercase tracking-wider">
            О программе
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => handleOpenExternal("https://pay.cloudtips.ru/p/191a048d")}
              className="mono-btn-primary px-2.5 py-1 text-[11px] flex items-center gap-1.5"
            >
              <Heart className="w-3 h-3" />
              <span>Поддержать проект</span>
            </button>
            <button
              type="button"
              onClick={() => handleOpenExternal("https://github.com/ItsLouan/VK-Archive")}
              className="mono-btn-secondary px-2.5 py-1 text-[11px] flex items-center gap-1.5"
            >
              <ExternalLink className="w-3 h-3" />
              <span>GitHub</span>
            </button>
          </div>
        </div>
        <div className="text-xs text-[var(--text-secondary)] space-y-1.5 leading-relaxed">
          <p className="m-0">
            <strong className="text-[var(--text-primary)]">VK Archive v{pkg.version}</strong>{" "}
            · Автор: <strong className="text-[var(--text-primary)]">ItsLouan</strong>
          </p>
          <p className="m-0 text-[11px] text-[var(--text-muted)]">
            Распространяется бесплатно под лицензией{" "}
            <strong className="text-[var(--text-primary)]">MIT</strong>. Все скачанные переписки и
            файлы хранятся только на вашем компьютере.
          </p>
        </div>
      </div>
    </div>
  );
};
