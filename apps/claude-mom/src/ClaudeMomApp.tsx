import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { ask } from "@tauri-apps/plugin-dialog";
import { Box, Check, ChevronRight, CircleAlert, Download, Eye, EyeOff, Folder, FolderOpen, KeyRound, Laptop, Link2, Loader2, Monitor, Play, Plus, RefreshCw, ShieldCheck, SlidersHorizontal, Square, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { GATEWAY_URL, SOURCE_LABELS, WINDOW_PRESETS, canLaunchClaude, claudeState, formatWindow, isOk, modelLabel, normalizeModels, profileProblem, setupSteps, type ClaudeStatus, type CommandResult, type UpstreamBook, type UpstreamModel, type UpstreamProfile } from "./model";
import { checkForUpdate, currentVersion, installUpdate, type UpdateState } from "./updates";
import desktopReleases from "../../../scripts/desktop-releases.json";

const appIcon = new URL("../src-tauri/icons/128x128.png", import.meta.url).href;
const desktopVersion = "19.39161.7";
const codeVersion = desktopReleases[desktopVersion]["win32-x64"].code.version;

type Notice = { text: string; tone: "ok" | "error" } | null;
type ClaudeAction = "launch" | "install" | "stop" | "trust";
type DesktopDownload = "win32-x64" | "darwin-arm64";
type PackageProgress = {
  component: "Desktop" | "Code";
  version: string;
  phase: "check" | "download" | "retry" | "resume" | "verify" | "install" | "ready";
  attempt: number;
  bytes: number;
  total: number;
  bytes_per_second?: number;
};

function transferSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1048576) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / 1048576).toFixed(1)} MiB`;
}

function PackageStatus({ progress }: { progress: PackageProgress }) {
  const { component, version, phase, attempt, bytes, total, bytes_per_second: speed = 0 } = progress;
  const percent = (phase === "download" || phase === "resume") && total > 0
    ? Math.floor(bytes * 1000 / total) / 10 : undefined;
  const label = {
    check: "正在校验", download: attempt > 1 ? `重新下载（第 ${attempt} 次）` : "正在下载",
    resume: "正在补下载中断的分段", verify: "正在校验安装包",
    retry: "下载失败，准备重试", install: "正在安装并校验", ready: "安装就绪",
  }[phase];
  return (
    <div className="cm-package">
      <div>
        <span role="status">{label} · {component} {version}</span>
        {percent !== undefined && (
          <span>
            {speed > 0 && bytes < total ? `${transferSize(speed)}/s · ` : ""}
            {transferSize(bytes)} / {transferSize(total)} · {bytes > 0 && percent === 0 ? "<0.1" : percent}%
          </span>
        )}
      </div>
      <progress aria-label={`${component} ${label}`} max={100} value={percent} />
    </div>
  );
}
type GroupMenu = { profile: UpstreamProfile; trigger: HTMLButtonElement; x: number; y: number };
type KeyImport = { id?: string; message: string; success: boolean };

const errorText = (cause: unknown) => (cause instanceof Error ? cause.message : String(cause));

function ErrorNotice({ text, dismiss }: { text: string; dismiss: () => void }) {
  const [feedback, setFeedback] = useState("");
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(text);
      setFeedback("已复制");
    } catch {
      setFeedback("请选中错误信息手动复制");
    }
  };
  const openLogs = async () => {
    try {
      await invoke("claude_mom_open_log_folder");
      setFeedback("");
    } catch (cause) {
      setFeedback(errorText(cause));
    }
  };
  return (
    <div className="cm-error-notice">
      <div role="alert">{text}</div>
      <div className="cm-error-actions">
        <button className="cm-link" type="button" onClick={copy}>复制错误</button>
        <button className="cm-link" type="button" onClick={openLogs}>打开日志目录</button>
        <span role="status">{feedback}</span>
        <button className="cm-link" type="button" onClick={dismiss}>关闭</button>
      </div>
    </div>
  );
}

export function ClaudeMomApp() {
  const [book, setBook] = useState<UpstreamBook>({ profiles: [], activeId: null });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [draft, setDraft] = useState<UpstreamProfile | null>(null);
  const [status, setStatus] = useState<ClaudeStatus | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [progress, setProgress] = useState<PackageProgress | null>(null);
  const [notice, setNotice] = useState<Notice>(null);
  const [groupMenu, setGroupMenu] = useState<GroupMenu | null>(null);
  const pending = useRef(false);
  const keyFileInput = useRef<HTMLInputElement>(null);
  const menuItem = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!groupMenu) return;
    menuItem.current?.focus();
    const close = () => setGroupMenu(null);
    const closeOutside = (event: PointerEvent) => {
      if (event.target instanceof Node && !menuItem.current?.parentElement?.contains(event.target)) close();
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" && event.key !== "Tab") return;
      event.preventDefault();
      groupMenu.trigger.focus();
      close();
    };
    window.addEventListener("pointerdown", closeOutside);
    window.addEventListener("keydown", onKey);
    window.addEventListener("resize", close);
    window.addEventListener("blur", close);
    window.addEventListener("scroll", close, true);
    return () => {
      window.removeEventListener("pointerdown", closeOutside);
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("resize", close);
      window.removeEventListener("blur", close);
      window.removeEventListener("scroll", close, true);
    };
  }, [groupMenu]);

  const say = (text: string, tone: "ok" | "error" = "ok") => setNotice(text ? { text, tone } : null);
  useEffect(() => {
    if (notice?.tone !== "ok") return;
    const timer = setTimeout(() => setNotice(null), 5000);
    return () => clearTimeout(timer);
  }, [notice]);
  const [version, setVersion] = useState("");
  const [update, setUpdate] = useState<UpdateState>({ phase: "idle" });

  // 启动时静默查一次更新：只在有新版本时提示，查不到（离线、限流）不打扰。
  useEffect(() => {
    void currentVersion().then(setVersion);
    const timer = setTimeout(() => {
      void checkForUpdate().then((result) => {
        if (result.phase === "available") setUpdate(result);
      });
    }, 5000);
    return () => clearTimeout(timer);
  }, []);

  const runUpdateCheck = async () => {
    setUpdate({ phase: "checking" });
    const result = await checkForUpdate();
    setUpdate(result);
    if (result.phase === "failed") say(`检查更新失败：${result.message}`, "error");
  };

  const runInstall = async () => {
    if (update.phase !== "available") return;
    const { update: pending, version: target } = update;
    setUpdate({ phase: "downloading", version: target, percent: null });
    try {
      await installUpdate(pending, (percent) => setUpdate({ phase: "downloading", version: target, percent }));
    } catch (cause) {
      setUpdate({ phase: "failed", message: errorText(cause) });
      say(`更新失败：${errorText(cause)}`, "error");
    }
  };

  const acceptBook = useCallback((result: CommandResult<UpstreamBook>, keepSelection?: string | null, keepDraft = false) => {
    const next = { profiles: result.profiles ?? [], activeId: result.activeId ?? null };
    setBook(next);
    const wanted = keepSelection ?? result.importedId ?? null;
    const target = next.profiles.find((profile) => profile.id === wanted) ?? next.profiles.find((profile) => profile.id === next.activeId) ?? next.profiles[0] ?? null;
    setSelectedId(target?.id ?? null);
    setDraft((current) => keepDraft && current && current.id === target?.id ? current : target ? { ...target } : null);
  }, []);

  const refreshStatus = useCallback(async () => {
    try {
      const result = await invoke<CommandResult<ClaudeStatus>>("claude_local_status");
      if (isOk(result)) setStatus(result);
      else say(result.message, "error");
    } catch (cause) {
      say(errorText(cause), "error");
    }
  }, []);

  // 先读分组，再检测 Claude 状态。
  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    let loadRevision = 0;
    const load = async (id?: string) => {
      const revision = ++loadRevision;
      try {
        const result = await invoke<CommandResult<UpstreamBook>>("claude_mom_load");
        if (disposed || revision !== loadRevision) return;
        acceptBook(result, id);
        if (!isOk(result)) say(result.message, "error");
      } catch (cause) {
        if (!disposed && revision === loadRevision) say(errorText(cause), "error");
      }
      if (!disposed && revision === loadRevision) await refreshStatus();
    };
    void (async () => {
      try {
        unlisten = await listen<KeyImport>("yclaude-key-imported", ({ payload }) => {
          if (disposed) return;
          say(payload.message, payload.success ? "ok" : "error");
          if (payload.success) void load(payload.id);
        });
      } catch (cause) {
        if (!disposed) say(errorText(cause), "error");
      }
      if (disposed) unlisten?.();
      else await load();
    })();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [acceptBook, refreshStatus]);

  // Claude 开着或本地服务在跑时每 3 秒刷新一次状态；闲着不轮询（检测要查进程和证书）。
  useEffect(() => {
    if ((!status?.running && !status?.claudeRunning) || busy) return;
    const timer = setInterval(() => void refreshStatus(), 3000);
    return () => clearInterval(timer);
  }, [status?.running, status?.claudeRunning, busy, refreshStatus]);

  /** 同一时间只做一件事；结束后刷新状态。 */
  const run = async <T,>(label: string, task: () => Promise<T>): Promise<T | undefined> => {
    if (pending.current || update.phase === "downloading") return undefined;
    pending.current = true;
    setBusy(label);
    let unlisten: UnlistenFn | undefined;
    let finished = false;
    try {
      if (label === "launch" || label === "install" || label === "download") {
        setNotice(null);
        setProgress({ component: "Desktop", version: desktopVersion, phase: "check", attempt: 0, bytes: 0, total: 0 });
        unlisten = await listen<PackageProgress>("yclaude-package-progress", ({ payload }) => {
          if (!finished) setProgress(payload);
        });
      }
      return await task();
    } catch (cause) {
      say(errorText(cause), "error");
      return undefined;
    } finally {
      finished = true;
      unlisten?.();
      setProgress(null);
      pending.current = false;
      setBusy(null);
    }
  };

  const openDesktopDownload = (platform: DesktopDownload) =>
    run("download", async () => {
      const path = await invoke<string>("open_desktop_download", { platform });
      say(`已校验并保存到：${path}`);
    });

  const claudeAction = (action: ClaudeAction) =>
    run(action, async () => {
      const result = await invoke<CommandResult<ClaudeStatus>>("claude_local_action", { action });
      if (isOk(result)) setStatus(result);
      say(result.message, isOk(result) ? "ok" : "error");
    });

  const bookCall = (label: string, command: string, args: Record<string, unknown>, keep?: string | null) =>
    run(label, async () => {
      const result = await invoke<CommandResult<UpstreamBook>>(command, args);
      if (isOk(result)) acceptBook(result, keep);
      say(result.message, isOk(result) ? "ok" : "error");
      await refreshStatus();
      return result;
    });

  const active = book.profiles.find((profile) => profile.id === book.activeId) ?? null;
  const dirty = useMemo(() => {
    if (!draft) return false;
    const saved = book.profiles.find((profile) => profile.id === draft.id);
    return !saved || JSON.stringify(saved) !== JSON.stringify(draft);
  }, [book, draft]);

  const select = (id: string) => {
    const profile = book.profiles.find((item) => item.id === id);
    if (!profile) return;
    setSelectedId(id);
    setDraft({ ...profile });
  };

  const showGroupMenu = (profile: UpstreamProfile, trigger: HTMLButtonElement, x: number, y: number) => {
    if (!pending.current) setGroupMenu({ profile, trigger, x, y });
  };

  const deleteProfile = (profile: UpstreamProfile) =>
    run("delete", async () => {
      const confirmed = await ask(`删除「${profile.name}」？`, {
        title: "删除分组", kind: "warning", okLabel: "删除", cancelLabel: "取消",
      });
      if (!confirmed) return;
      const result = await invoke<CommandResult<UpstreamBook>>("claude_mom_delete_profile", { id: profile.id });
      if (isOk(result)) acceptBook(result, selectedId, selectedId !== profile.id);
      say(result.message, isOk(result) ? "ok" : "error");
      await refreshStatus();
    });

  const importKey = (file: File) =>
    run("import", async () => {
      if (file.size > 16 * 1024) return say("导出文件太大", "error");
      const content = await file.text();
      const result = await invoke<CommandResult<UpstreamBook>>("claude_mom_import_web_key", { content });
      if (isOk(result)) {
        acceptBook(result);
        await refreshStatus();
      }
      say(result.message, isOk(result) ? "ok" : "error");
    });

  const saveDraft = async (activate: boolean) => {
    if (!draft) return;
    const problem = profileProblem(draft);
    if (problem) return say(problem, "error");
    const profile = { ...draft, models: normalizeModels(draft.models, draft.model) };
    await bookCall("save", "claude_mom_save_profile", { profile, activate }, draft.id);
  };

  const fetchModels = () =>
    run("models", async () => {
      if (!draft) return;
      const result = await invoke<CommandResult<{ models: UpstreamModel[] }>>("claude_mom_fetch_models", { apiKey: draft.apiKey });
      if (!isOk(result)) return say(result.message, "error");
      const ids = result.models.map((model) => model.id);
      setDraft((current) => {
        if (!current || current.id !== draft.id || current.apiKey !== draft.apiKey) return current;
        const model = current.model || ids[0] || "";
        const window = result.models.find((item) => item.id === model)?.contextWindow ?? current.contextWindow;
        const names = Object.fromEntries(result.models.filter((item) => item.displayName).map((item) => [item.id, item.displayName as string]));
        return { ...current, models: normalizeModels(ids, model), model, contextWindow: window ?? null, modelNames: { ...current.modelNames, ...names } };
      });
      say(result.message);
    });

  const state = claudeState(status, busy === "launch" || busy === "stop" ? busy : null);
  // The empty state already explains how to import the first group.
  const setup = setupSteps(status, active);
  const steps = setup.filter((step) => step.id !== "upstream" || draft !== null);
  const showWarning = status?.warning && !setup.length;
  const canLaunch = canLaunchClaude(status, active);
  const showStop = Boolean(status?.running || status?.localProcess);

  return (
    <div className="cm-shell">
      <aside className="cm-side">
        <div className="cm-side-head" data-tauri-drag-region>
          <span className="cm-brand"><img alt="" src={appIcon} />YClaude</span>
        </div>
        <div className="cm-side-label">
          <span>我的分组</span>
          <button aria-label="导入分组" className="cm-icon" disabled={busy !== null} onClick={() => keyFileInput.current?.click()} title="打开网页导出的 YClaude Key 文件" type="button">
            {busy === "import" ? <Loader2 className="cm-spin" /> : <Plus />}
          </button>
        </div>
        <nav className="cm-list" aria-label="分组">
          {book.profiles.map((profile) => (
            <button
              aria-current={profile.id === selectedId ? "true" : undefined}
              className="cm-item"
              key={profile.id}
              onClick={() => select(profile.id)}
              onContextMenu={(event) => {
                event.preventDefault();
                showGroupMenu(profile, event.currentTarget, event.clientX, event.clientY);
              }}
              onDoubleClick={() => { if (!profileProblem(profile)) void bookCall("activate", "claude_mom_set_active", { id: profile.id }, profile.id); }}
              onKeyDown={(event) => {
                if (event.key !== "ContextMenu" && !(event.key === "F10" && event.shiftKey)) return;
                event.preventDefault();
                const rect = event.currentTarget.getBoundingClientRect();
                showGroupMenu(profile, event.currentTarget, rect.left, rect.bottom);
              }}
              title="双击设为当前，右键打开菜单"
              type="button"
            >
              <span className="cm-group-icon" data-on={profile.id === book.activeId || undefined}>
                {profile.id === book.activeId ? <Check aria-label="使用中" /> : <Folder aria-hidden="true" />}
              </span>
              <span className="cm-item-text">
                <span className="cm-item-name">{profile.name}</span>
                <span className="cm-item-sub">{profile.model ? modelLabel(profile, profile.model) : "未选模型"}</span>
              </span>
              {profile.source !== "manual" && profile.source !== "ccswitch" ? <span className="cm-tag">{SOURCE_LABELS[profile.source] ?? profile.source}</span> : null}
            </button>
          ))}
          {!book.profiles.length && !draft ? <p className="cm-empty"><Folder aria-hidden="true" />暂无分组</p> : null}
        </nav>
        {groupMenu ? (
          <div aria-label={groupMenu.profile.name} className="cm-menu cm-group-menu" role="menu"
            style={{
              left: `clamp(0px, ${groupMenu.x}px, calc(100vw - 136px))`,
              top: `clamp(0px, ${groupMenu.y}px, calc(100vh - 40px))`,
            }}
          >
            <button className="cm-btn-danger" ref={menuItem} role="menuitem" type="button" onClick={() => {
              setGroupMenu(null);
              groupMenu.trigger.focus();
              void deleteProfile(groupMenu.profile);
            }}>
              <Trash2 aria-hidden="true" />删除分组
            </button>
          </div>
        ) : null}
        <footer className="cm-side-foot">
          <div className="cm-about">
            <span>{version ? `YClaude ${version}` : "YClaude"}</span>
            {update.phase === "available" ? (
              <button className="cm-link" disabled={busy !== null} onClick={() => void runInstall()} type="button">更新到 {update.version}</button>
            ) : update.phase === "downloading" ? (
              <span role="status">正在更新{update.percent != null ? ` · ${update.percent}%` : "…"}</span>
            ) : (
              <button className="cm-link" disabled={update.phase === "checking"} onClick={() => void runUpdateCheck()} type="button">
                {update.phase === "checking" ? "检查中…" : update.phase === "latest" ? "已是最新" : "检查更新"}
              </button>
            )}
          </div>
          <div className="cm-desktop-downloads" role="group" aria-label={`Claude Desktop ${desktopVersion} 安装`}>
            <div className="cm-download-title">
              <strong>Claude Desktop {desktopVersion}</strong>
              <span>Claude Code {codeVersion}</span>
            </div>
            {status?.canInstallDesktop ? (
              <button className="cm-link" disabled={busy !== null || update.phase === "downloading" || status.claudeRunning}
                onClick={() => void claudeAction("install")}
                title={status.claudeRunning ? "先完全退出 Claude 再安装" : "安装或修复当前设备的固定版本，完成后不启动"} type="button">
                {busy === "install" ? <Loader2 className="cm-spin" aria-hidden="true" /> : <Box aria-hidden="true" />}
                <span>{busy === "install" ? "正在准备安装…" : "安装 Desktop 和 Code"}</span>
              </button>
            ) : (
              <>
                <button className="cm-link" disabled={!status || busy !== null || update.phase === "downloading"} onClick={() => void openDesktopDownload("win32-x64")} type="button">
                  <Monitor aria-hidden="true" />下载 Windows x64<Download aria-hidden="true" />
                </button>
                <button className="cm-link" disabled={!status || busy !== null || update.phase === "downloading"} onClick={() => void openDesktopDownload("darwin-arm64")} type="button">
                  <Laptop aria-hidden="true" />下载 Mac Apple Silicon<Download aria-hidden="true" />
                </button>
              </>
            )}
          </div>
        </footer>
      </aside>

      <main className="cm-main">
        <header className="cm-toolbar" data-tauri-drag-region>
          <span className="cm-dot" data-tone={state.tone} />
          <div className="cm-toolbar-text" data-tauri-drag-region>
            <strong>{state.text}</strong>
            <span>
              {status && !status.supported
                ? status.canInstallDesktop ? `Desktop ${desktopVersion} · Code ${codeVersion}` : "需要先安装官方 Claude Desktop"
                : active ? `${active.name} · ${active.model ? modelLabel(active, active.model) : "未选模型"}` : "Claude Desktop"}
            </span>
          </div>
          <div className="cm-toolbar-actions">
            <input
              accept=".json"
              hidden
              ref={keyFileInput}
              type="file"
              onChange={(event) => {
                const file = event.currentTarget.files?.[0];
                event.currentTarget.value = "";
                if (file) void importKey(file);
              }}
            />
            <button aria-label="重新检测" className="cm-icon" disabled={busy !== null} onClick={() => void run("detect", refreshStatus)} title="重新检测" type="button">
              <RefreshCw className={busy === "detect" ? "cm-spin" : undefined} />
            </button>
            {showStop ? (
              <button className="cm-btn" disabled={busy !== null} onClick={() => void claudeAction("stop")} type="button"><Square />停止</button>
            ) : null}
            <button className="cm-btn cm-btn-primary" disabled={busy !== null || update.phase === "downloading" || !canLaunch} onClick={() => void claudeAction("launch")} title={status?.claudeRunning ? "先完全退出 Claude 再启动" : undefined} type="button">
              {busy === "launch" ? <Loader2 className="cm-spin" /> : <Play fill="currentColor" />}启动 Claude
            </button>
          </div>
        </header>

        {progress ? <PackageStatus progress={progress} /> : null}
        {steps.length || status?.needsRestart || showWarning ? (
          <div className="cm-banners">
            {steps.map((step) => (
              <div className="cm-banner" key={step.id}>
                <CircleAlert aria-hidden="true" />
                <span>{step.text}</span>
                {step.id === "trust" ? (
                  <button className="cm-btn cm-btn-small" disabled={busy !== null} onClick={() => void claudeAction("trust")} type="button"><ShieldCheck />信任证书</button>
                ) : null}
              </div>
            ))}
            {status?.needsRestart ? <div className="cm-banner" data-tone="info"><span>设置变了：完全退出 Claude 后重新启动生效。</span></div> : null}
            {showWarning ? <div className="cm-banner"><CircleAlert aria-hidden="true" /><span>{status.warning}</span></div> : null}
          </div>
        ) : null}

        <section className="cm-body">
          {draft ? (
            <UpstreamEditor
              active={draft.id === book.activeId}
              busy={busy}
              dirty={dirty}
              draft={draft}
              key={draft.id}
              onActivate={() => void bookCall("activate", "claude_mom_set_active", { id: draft.id }, draft.id)}
              onChange={setDraft}
              onDelete={() => void deleteProfile(draft)}
              onDiscard={() => {
                const saved = book.profiles.find((profile) => profile.id === draft.id);
                if (saved) setDraft({ ...saved });
              }}
              onFetchModels={() => void fetchModels()}
              onSave={(activate) => void saveDraft(activate)}
            />
          ) : (
            <div className="cm-placeholder">
              <div className="cm-key-art" aria-hidden="true"><span><KeyRound /></span></div>
              <h1>导入第一个分组</h1>
              <p>选择从网页导出的 YClaude Key 文件（.json）</p>
              <button className="cm-btn cm-btn-primary" disabled={busy !== null} onClick={() => keyFileInput.current?.click()} type="button">
                {busy === "import" ? <Loader2 className="cm-spin" /> : <FolderOpen />}打开 Key 文件
              </button>
            </div>
          )}
        </section>

        {notice?.tone === "error" ? (
          <ErrorNotice key={notice.text} text={notice.text} dismiss={() => setNotice(null)} />
        ) : null}
        <footer className="cm-status">
          <span className="cm-service"><span className="cm-dot" data-tone={status?.port ? "ok" : "off"} />{status?.port ? `本地服务 · 端口 ${status.port}` : "本地服务未运行"}</span>
          {notice?.tone === "ok" ? (
            <span className="cm-notice" role="status">
              <span className="cm-ellipsis">{notice.text}</span>
              <button aria-label="关闭提示" onClick={() => setNotice(null)} type="button"><X /></button>
            </span>
          ) : null}
        </footer>
      </main>
    </div>
  );
}

function Field({ label, hint, children }: { label: string; hint?: string; children: ReactNode }) {
  return (
    <label className="cm-field">
      <span className="cm-field-label">{label}</span>
      <span className="cm-field-control">{children}</span>
      {hint ? <span className="cm-field-hint">{hint}</span> : null}
    </label>
  );
}

function UpstreamEditor({ draft, active, dirty, busy, onChange, onSave, onActivate, onDelete, onDiscard, onFetchModels }: {
  draft: UpstreamProfile;
  active: boolean;
  dirty: boolean;
  busy: string | null;
  onChange: (next: UpstreamProfile) => void;
  onSave: (activate: boolean) => void;
  onActivate: () => void;
  onDelete: () => void;
  onDiscard: () => void;
  onFetchModels: () => void;
}) {
  const [showKey, setShowKey] = useState(false);
  const [newModel, setNewModel] = useState("");
  // 地址和 Key 填好以后很少改：默认收成一行，新建或没填时才展开。
  const [editConnection, setEditConnection] = useState(!draft.id || !draft.baseUrl);
  useEffect(() => setEditConnection(!draft.id || !draft.baseUrl), [draft.id]);
  const set = (patch: Partial<UpstreamProfile>) => onChange({ ...draft, ...patch });
  const preset = WINDOW_PRESETS.find((item) => item.value === draft.contextWindow);
  const options = draft.model && !draft.models.includes(draft.model) ? [draft.model, ...draft.models] : draft.models;
  const addModel = () => {
    const model = newModel.trim();
    if (!model) return;
    set({ models: normalizeModels([...draft.models, model]), model: draft.model || model });
    setNewModel("");
  };
  return (
    <div className="cm-editor">
      <div className="cm-editor-head">
        <input aria-label="分组名称" className="cm-title-input" onChange={(event) => set({ name: event.currentTarget.value })} placeholder="分组名称" value={draft.name} />
        {active ? <span className="cm-tag" data-tone="ok"><Check />使用中</span> : null}
      </div>

      <section className="cm-card">
        <div className="cm-card-label"><Link2 aria-hidden="true" />连接</div>
        {editConnection ? (
          <div className="cm-form">
            <Field label="Base URL">
              <span className="cm-mono">{GATEWAY_URL}</span>
            </Field>
            <Field label="Key">
              <input autoComplete="off" onChange={(event) => set({ apiKey: event.currentTarget.value })} placeholder="sk-…" spellCheck={false} type={showKey ? "text" : "password"} value={draft.apiKey} />
              <button aria-label={showKey ? "隐藏 Key" : "显示 Key"} className="cm-icon" onClick={() => setShowKey((value) => !value)} type="button">{showKey ? <EyeOff /> : <Eye />}</button>
            </Field>
          </div>
        ) : (
          <div className="cm-card-line">
            <span className="cm-mono cm-ellipsis" title={GATEWAY_URL}>{GATEWAY_URL}</span>
            {draft.source !== "manual" && draft.source !== "ccswitch" ? <span className="cm-tag">来自 {SOURCE_LABELS[draft.source] ?? draft.source}</span> : null}
            <button className="cm-link" onClick={() => setEditConnection(true)} type="button">修改</button>
          </div>
        )}
      </section>

      <section className="cm-card">
        <div className="cm-card-label"><Box aria-hidden="true" />模型</div>
        <div className="cm-card-line">
          {options.length ? (
            <select aria-label="默认模型" className="cm-grow" onChange={(event) => set({ model: event.currentTarget.value })} value={draft.model}>
              {!draft.model ? <option value="">选一个默认模型</option> : null}
              {options.map((model) => <option key={model} value={model}>{modelLabel(draft, model)}</option>)}
            </select>
          ) : (
            <input aria-label="默认模型" className="cm-grow" onChange={(event) => set({ model: event.currentTarget.value })} placeholder="先拉取模型，或直接填模型名" spellCheck={false} value={draft.model} />
          )}
          <button aria-label="拉取模型" className="cm-icon" disabled={busy !== null || !draft.apiKey.trim()} onClick={onFetchModels} title="拉取分组模型列表" type="button">
            {busy === "models" ? <Loader2 className="cm-spin" /> : <RefreshCw />}
          </button>
        </div>
        {draft.models.length > 1 ? <p className="cm-field-hint">在 Claude 里还能切换另外 {draft.models.length - 1} 个模型。</p> : null}
      </section>

      <details className="cm-more">
        <summary><SlidersHorizontal aria-hidden="true" />高级设置<ChevronRight className="cm-chevron" aria-hidden="true" /></summary>
        <div className="cm-form">
          <Field hint="标题生成等小任务用，留空同默认模型" label="快速模型">
            <select onChange={(event) => set({ smallModel: event.currentTarget.value })} value={draft.smallModel}>
              <option value="">同默认模型</option>
              {options.map((model) => <option key={model} value={model}>{modelLabel(draft, model)}</option>)}
            </select>
          </Field>
          <Field label="上下文窗口">
            <select onChange={(event) => set({ contextWindow: event.currentTarget.value === "" ? null : Number(event.currentTarget.value) })} value={draft.contextWindow == null ? "" : String(draft.contextWindow)}>
              {WINDOW_PRESETS.map((item) => <option key={item.label} value={item.value == null ? "" : String(item.value)}>{item.label}</option>)}
              {!preset && draft.contextWindow ? <option value={String(draft.contextWindow)}>{formatWindow(draft.contextWindow)}</option> : null}
            </select>
          </Field>
          <div className="cm-field">
            <span className="cm-field-label">可选模型</span>
            <div className="cm-chips">
              {draft.models.map((model) => (
                <span className="cm-chip" data-primary={model === draft.model || undefined} key={model}>
                  <button onClick={() => set({ model })} title={`${model}（点一下设为默认）`} type="button">{modelLabel(draft, model)}</button>
                  <button aria-label={`移除 ${model}`} onClick={() => set({ models: draft.models.filter((item) => item !== model), model: draft.model === model ? "" : draft.model })} type="button"><X /></button>
                </span>
              ))}
              <input
                aria-label="添加模型"
                className="cm-chip-input"
                onChange={(event) => setNewModel(event.currentTarget.value)}
                onKeyDown={(event) => { if (event.key === "Enter") { event.preventDefault(); addModel(); } }}
                placeholder="添加模型，回车"
                spellCheck={false}
                value={newModel}
              />
            </div>
          </div>
          {draft.id ? (
            <div className="cm-row-actions">
              <button className="cm-btn cm-btn-small cm-btn-danger" disabled={busy !== null} onClick={onDelete} type="button"><Trash2 />删除分组</button>
            </div>
          ) : null}
        </div>
      </details>

      {dirty || (draft.id && !active) ? (
        <div className="cm-editor-foot">
          <span className="cm-spacer" />
          {dirty ? <button className="cm-btn cm-btn-quiet" disabled={busy !== null} onClick={onDiscard} type="button">放弃修改</button> : null}
          {!dirty && draft.id && !active ? <button className="cm-btn cm-btn-primary" disabled={busy !== null} onClick={onActivate} type="button">使用这组</button> : null}
          {dirty ? <button className="cm-btn" disabled={busy !== null} onClick={() => onSave(false)} type="button">保存</button> : null}
          {dirty ? <button className="cm-btn cm-btn-primary" disabled={busy !== null} onClick={() => onSave(true)} type="button">保存并使用</button> : null}
        </div>
      ) : null}
    </div>
  );
}
