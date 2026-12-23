import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AlbumPhotoDto,
  AppSettings,
  ArchivedAlbumDto,
  AuthBridgeSessionDto,
  AuthStatusDto,
  AutoSyncStatusDto,
  CaptchaPromptEvent,
  ConversationsPage,
  DialogAnalyticsDto,
  DownloadedUpdateDto,
  DuplicatesReportDto,
  ExportResult,
  ImportProgressEvent,
  ImportSummary,
  IntegrityProgressEvent,
  IntegrityRepairItem,
  IntegrityReportDto,
  IntegrityResetResult,
  MessageContextDto,
  MessageDto,
  PeerRecord,
  ResolveDuplicatesRequest,
  ResolveDuplicatesResult,
  SearchHitDto,
  SyncLogEvent,
  SyncProgressEvent,
  UpdateInfoDto,
  VkAlbumsListResponse,
  VoiceMessageItemDto,
  WallPostDto,
  WallSourceDto,
  WhisperDownloadProgressEvent,
  WhisperModelInfo,
  WhisperProgressEvent,
  WhisperStatusDto,
} from "../types/archive";

const hasTauriRuntime = (): boolean =>
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export const api = {
  authGetStatus: () => invoke<AuthStatusDto>("auth_get_status"),
  authRestoreFromKeychain: () => invoke<AuthStatusDto>("auth_restore_from_keychain"),
  authLoginToken: (rawInput: string, remember: boolean) =>
    invoke<AuthStatusDto>("auth_login_token", { rawInput, remember }),
  authCheckPermissions: () => invoke<AuthStatusDto>("auth_check_permissions"),
  authLogout: () => invoke<AuthStatusDto>("auth_logout"),

  settingsGet: () => invoke<AppSettings>("settings_get"),
  settingsUpdate: (newSettings: AppSettings) =>
    invoke<AppSettings>("settings_update", { newSettings }),
  autosyncGetStatus: () => invoke<AutoSyncStatusDto>("autosync_get_status"),
  autosyncTriggerNow: () => invoke<AutoSyncStatusDto>("autosync_trigger_now"),
  whisperGetStatus: () => invoke<WhisperStatusDto>("whisper_get_status"),
  whisperDownloadModel: (modelId: string) =>
    invoke<WhisperModelInfo>("whisper_download_model", { modelId }),
  whisperTranscribeStart: (req: {
    peerId?: number | null;
    attachmentIds?: number[] | null;
    modelId?: string | null;
    language?: string | null;
  }) => invoke<void>("whisper_transcribe_start", { req }),
  whisperTranscribeStop: () => invoke<void>("whisper_transcribe_stop"),
  archiveOpenFolder: (subpath?: string) =>
    invoke<void>("archive_open_folder", { subpath: subpath ?? null }),

  vkListConversations: (offset: number, count: number) =>
    invoke<ConversationsPage>("vk_list_conversations", { offset, count }),
  vkResolvePeer: (peerId: number) =>
    invoke<PeerRecord>("vk_resolve_peer", { peerId }),
  vkListPhotoAlbums: (ownerInput?: string | null) =>
    invoke<VkAlbumsListResponse>("vk_list_photo_albums", {
      ownerInput: ownerInput ?? null,
    }),

  syncStart: (req: {
    peerIds: number[];
    enabledMediaTypes: string[];
    fullRescan: boolean;
  }) => invoke<void>("sync_start", { req }),
  syncAlbumsStart: (req: {
    ownerId: number;
    ownerName: string;
    albums: {
      albumId: number;
      title: string;
      description: string;
      size: number;
      coverUrl: string | null;
    }[];
    fullRescan?: boolean;
  }) => invoke<void>("sync_albums_start", { req }),
  syncWallStart: (req: {
    mode: "wall" | "fave";
    ownerInput?: string | null;
    downloadMedia: boolean;
    maxPosts?: number | null;
    fullRescan?: boolean;
  }) => invoke<void>("sync_wall_start", { req }),
  archiveListWallSources: () =>
    invoke<WallSourceDto[]>("archive_list_wall_sources"),
  archiveGetWallPosts: (
    sourceKind: string,
    ownerId: number | null,
    query: string | null,
    limit: number,
    offset: number
  ) =>
    invoke<WallPostDto[]>("archive_get_wall_posts", {
      sourceKind,
      ownerId,
      query,
      limit,
      offset,
    }),
  archiveExportWall: (
    sourceKind: string,
    ownerId: number | null,
    format: "json" | "html"
  ) =>
    invoke<ExportResult>("archive_export_wall", {
      sourceKind,
      ownerId,
      format,
    }),
  syncPause: () => invoke<void>("sync_pause"),
  syncResume: () => invoke<void>("sync_resume"),
  syncStop: () => invoke<void>("sync_stop"),
  syncGetStatus: () => invoke<SyncProgressEvent>("sync_get_status"),
  syncSubmitCaptcha: (sid: string, key: string | null) =>
    invoke<void>("sync_submit_captcha", { sid, key }),

  archiveListPeers: () => invoke<PeerRecord[]>("archive_list_peers"),
  archiveListAlbums: () => invoke<ArchivedAlbumDto[]>("archive_list_albums"),
  archiveGetAlbumPhotos: (
    ownerId: number,
    albumId: number,
    limit: number,
    offset: number
  ) =>
    invoke<AlbumPhotoDto[]>("archive_get_album_photos", {
      ownerId,
      albumId,
      limit,
      offset,
    }),
  archiveFindDuplicates: (limit?: number) =>
    invoke<DuplicatesReportDto>("archive_find_duplicates", {
      limit: limit ?? 200,
    }),
  archiveResolveDuplicates: (req: ResolveDuplicatesRequest) =>
    invoke<ResolveDuplicatesResult>("archive_resolve_duplicates", { req }),
  archiveVerifyIntegrity: (verifyHashes: boolean) =>
    invoke<IntegrityReportDto>("archive_verify_integrity", { verifyHashes }),
  archiveResetIntegrityItems: (items: IntegrityRepairItem[]) =>
    invoke<IntegrityResetResult>("archive_reset_integrity_items", { items }),
  syncRepairMissing: (items: IntegrityRepairItem[]) =>
    invoke<void>("sync_repair_missing", { items }),
  archiveGetMessages: (
    peerId: number,
    limit: number,
    offset: number,
    attTypeFilter?: string | null,
    dateFrom?: number | null,
    dateTo?: number | null
  ) =>
    invoke<MessageDto[]>("archive_get_messages", {
      peerId,
      limit,
      offset,
      attTypeFilter: attTypeFilter ?? null,
      dateFrom: dateFrom ?? null,
      dateTo: dateTo ?? null,
    }),
  archiveGetMessageContext: (
    peerId: number,
    messageId: number,
    before?: number,
    after?: number
  ) =>
    invoke<MessageContextDto>("archive_get_message_context", {
      peerId,
      messageId,
      before: before ?? 40,
      after: after ?? 40,
    }),
  archiveSearchFts: (query: {
    query: string;
    peerId?: number | null;
    dateFrom?: number | null;
    dateTo?: number | null;
    sourceKind?: string | null;
    attType?: string | null;
    limit?: number;
    offset?: number;
  }) => invoke<SearchHitDto[]>("archive_search_fts", { query }),

  archiveListVoiceMessages: (filter: {
    peerId?: number | null;
    transcriptFilter?: string | null;
    query?: string | null;
    limit?: number;
    offset?: number;
  }) => invoke<VoiceMessageItemDto[]>("archive_list_voice_messages", { filter }),

  archiveExportTranscripts: (
    peerId: number | null,
    format: "txt" | "md" | "json"
  ) =>
    invoke<ExportResult>("archive_export_transcripts", {
      peerId,
      format,
    }),

  archiveGetAnalytics: (peerId?: number | null) =>
    invoke<DialogAnalyticsDto>("archive_get_analytics", { peerId: peerId ?? null }),

  archiveExportDialog: (
    peerId: number,
    format: "json" | "html"
  ) =>
    invoke<ExportResult>("archive_export_dialog", {
      peerId,
      format,
    }),

  importVkZip: (zipPath: string) =>
    invoke<ImportSummary>("import_vk_zip", { zipPath }),
  openExternalUrl: (url: string) => invoke<void>("open_external_url", { url }),
  authStartBrowserBridge: (remember: boolean) =>
    invoke<AuthBridgeSessionDto>("auth_start_browser_bridge", { remember }),
  authStopBrowserBridge: () => invoke<void>("auth_stop_browser_bridge"),
  updateCheck: () => invoke<UpdateInfoDto>("update_check"),
  updateDownloadAndVerify: (
    assetUrl: string,
    assetName: string,
    sha256sumsUrl?: string | null
  ) =>
    invoke<DownloadedUpdateDto>("update_download_and_verify", {
      assetUrl,
      assetName,
      sha256sumsUrl: sha256sumsUrl ?? null,
    }),
  updateLaunchInstaller: (filePath: string) =>
    invoke<void>("update_launch_installer", { filePath }),

  onSyncProgress: (cb: (ev: SyncProgressEvent) => void): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<SyncProgressEvent>("sync:progress", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onSyncLog: (cb: (ev: SyncLogEvent) => void): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<SyncLogEvent>("sync:log", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onSyncCaptcha: (cb: (ev: CaptchaPromptEvent) => void): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<CaptchaPromptEvent>("sync:captcha", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onImportProgress: (cb: (ev: ImportProgressEvent) => void): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<ImportProgressEvent>("import:progress", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onAuthBridgeCompleted: (cb: (ev: AuthStatusDto) => void): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<AuthStatusDto>("auth:bridge-completed", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onIntegrityProgress: (
    cb: (ev: IntegrityProgressEvent) => void
  ): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<IntegrityProgressEvent>("integrity:progress", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onAutoSyncStatus: (
    cb: (ev: AutoSyncStatusDto) => void
  ): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<AutoSyncStatusDto>("autosync:status", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onWhisperProgress: (
    cb: (ev: WhisperProgressEvent) => void
  ): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<WhisperProgressEvent>("whisper:progress", (e) => cb(e.payload))
      : Promise.resolve(() => {}),
  onWhisperDownloadProgress: (
    cb: (ev: WhisperDownloadProgressEvent) => void
  ): Promise<UnlistenFn> =>
    hasTauriRuntime()
      ? listen<WhisperDownloadProgressEvent>("whisper:download-progress", (e) =>
          cb(e.payload)
        )
      : Promise.resolve(() => {}),
};
