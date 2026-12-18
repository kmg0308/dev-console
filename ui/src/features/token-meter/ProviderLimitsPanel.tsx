import { CaretDown, CaretRight, Check, DotsThree, Folder, Gauge, Plus } from "@phosphor-icons/react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { pickDirectory } from "../../folder-dialog";
import { WeeklyHistory } from "./WeeklyHistory";
import { remainingLimitPercent, type WeeklyHistorySample } from "./limitHistory";

export type Provider = "codex" | "antigravity" | "claude";
type Timestamp = string | number;

type LimitWindow = {
  key: string;
  label: string;
  durationMinutes: number;
  usedPercent: number;
  resetsAt?: string | null;
};

type ProviderAccount = {
  id: string;
  provider: Provider;
  label: string;
  dataDir?: string;
  email?: string;
  planType?: string;
  managed?: boolean;
  workspaceName?: string;
  remoteDevice?: string;
  fetchedAt?: string;
  error?: string;
  limits?: {
    fetchedAt: string;
    windows: LimitWindow[];
    resetCredits?: { availableCount: number; expirations: string[] };
  };
  history: Record<string, WeeklyHistorySample[]>;
  claude?: { loggedIn: boolean; configDirectory?: string; loginExpiresAt?: string };
  activity?: { fiveHour: string; weekly: string };
};

type ProviderAccounts = {
  accounts: ProviderAccount[];
  activeAccounts: Partial<Record<Provider, string>>;
  refreshError?: string;
};

const providers: Array<[Provider, string]> = [["codex", "Codex"], ["antigravity", "Antigravity"], ["claude", "Claude Code"]];
const time = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });

function message(reason: unknown) {
  return reason instanceof Error ? reason.message : String(reason);
}

function resetCountdown(reset: string, now: number) {
  const minutes = Math.max(0, Math.ceil((Date.parse(reset) - now) / 60_000));
  if (minutes >= 1440) return `${Math.floor(minutes / 1440)}d ${Math.floor(minutes % 1440 / 60)}h`;
  if (minutes >= 60) return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
  return `${minutes}m`;
}

export function ProviderLimitsPanel({ source, revision, advancedActions, onSourcesChanged, formatTokens, formatDate }: {
  source: "all" | Provider;
  revision: number;
  advancedActions: HTMLDivElement | null;
  onSourcesChanged: () => void;
  formatTokens: (value: string) => string;
  formatDate: (value?: Timestamp, short?: boolean) => string;
}) {
  const [tab, setTab] = useState<Provider>("codex");
  const provider = source === "all" ? tab : source;
  const name = providers.find(([id]) => id === provider)?.[1];
  const [result, setResult] = useState<ProviderAccounts>();
  const [error, setError] = useState<string>();
  const [refreshing, setRefreshing] = useState(false);
  const [readError, setReadError] = useState<string>();
  const [notice, setNotice] = useState<string>();
  const [selection, setSelection] = useState<{ provider: Provider; id: string }>();
  const [menu, setMenu] = useState<"accounts" | "manage">();
  const [folderFeedback, setFolderFeedback] = useState<{ text: string; error?: boolean }>();
  const accountActions = useRef<HTMLDivElement>(null);
  const menuTrigger = useRef<HTMLButtonElement>(null);
  const [busy, setBusy] = useState(false);
  const [login, setLogin] = useState<{ attemptId: string; phase: string }>();
  const [refreshingAccount, setRefreshingAccount] = useState<string>();
  const [now, setNow] = useState(Date.now);
  const request = useRef(0);
  const mounted = useRef(false);
  const refreshRequest = useRef<Promise<void> | undefined>(undefined);

  const load = useCallback(async (refresh = false) => {
    const query = ++request.current;
    try {
      const response = await invoke<ProviderAccounts>("token_meter_provider_accounts", { refresh });
      if (mounted.current && query === request.current) {
        setResult(response);
        setReadError(response.refreshError ?? undefined);
      }
    } catch (reason) {
      if (mounted.current && query === request.current) setReadError(message(reason));
    }
  }, []);

  const refresh = useCallback(() => {
    if (refreshRequest.current) return refreshRequest.current;
    setRefreshing(true);
    const task = load(true).finally(() => {
      refreshRequest.current = undefined;
      setRefreshing(false);
    });
    refreshRequest.current = task;
    return task;
  }, [load]);

  useEffect(() => {
    if (mounted.current && !refreshRequest.current) void load();
  }, [load, revision]);

  useEffect(() => {
    mounted.current = true;
    let current = true;
    function poll() {
      if (document.visibilityState === "visible") void refresh();
    }
    void load().then(() => {
      if (current) poll();
    });
    document.addEventListener("visibilitychange", poll);
    const timer = window.setInterval(poll, 60_000);
    const clock = window.setInterval(() => setNow(Date.now()), 15_000);
    return () => {
      current = false;
      window.clearInterval(timer);
      window.clearInterval(clock);
      document.removeEventListener("visibilitychange", poll);
      mounted.current = false;
    };
  }, [load, refresh]);

  useEffect(() => {
    if (!menu) return;
    function closeOutside(event: PointerEvent) {
      if (event.target instanceof Node && !accountActions.current?.contains(event.target)) setMenu(undefined);
    }
    document.addEventListener("pointerdown", closeOutside);
    return () => document.removeEventListener("pointerdown", closeOutside);
  }, [menu]);

  const providerAccounts = result?.accounts.filter((account) => account.provider === provider) ?? [];
  const previousReadings = provider === "antigravity" ? providerAccounts.find((account) => account.id === "default") : undefined;
  const accounts = providerAccounts.filter((account) => account !== previousReadings);
  const selectedId = selection?.provider === provider ? selection.id : result?.activeAccounts[provider];
  const selected = accounts.find((account) => account.id === (selectedId ?? (provider === "antigravity" ? "cli" : "default"))) ?? accounts[0];
  const selectedDetail = selected && accountDetail(selected, formatDate);
  const updated = selected?.limits?.fetchedAt ?? (provider === "claude" && !selected?.error ? selected?.fetchedAt : undefined);
  const windows = selected?.limits?.windows ?? [];
  const weeklyWindows = windows.filter((window) => window.durationMinutes === 10080);
  const blocked = busy || !!login;
  const pendingAccount = selected && refreshingAccount === `${selected.provider}:${selected.id}`;

  function closeMenu(restoreFocus = true) {
    setMenu(undefined);
    if (restoreFocus) menuTrigger.current?.focus();
  }

  async function selectAccount(account: ProviderAccount) {
    if (blocked) return;
    closeMenu();
    if (account.id === selected?.id) return;
    setSelection({ provider: account.provider, id: account.id });
    setBusy(true);
    setError(undefined);
    setNotice(undefined);
    try {
      await invoke("token_meter_select_account", { provider: account.provider, accountId: account.id });
      ++request.current;
      setResult((previous) => previous && ({
        ...previous,
        activeAccounts: { ...previous.activeAccounts, [account.provider]: account.id },
      }));
    } catch (reason) {
      setError(message(reason));
    } finally {
      setSelection(undefined);
      setBusy(false);
    }
  }

  async function refreshAccount(account: ProviderAccount) {
    setRefreshingAccount(`${account.provider}:${account.id}`);
    setError(undefined);
    let failure: string | undefined;
    try {
      for (const delay of [0, 350, 750]) {
        if (delay) await new Promise((resolve) => window.setTimeout(resolve, delay));
        try {
          await invoke("token_meter_refresh_provider_account", { provider: account.provider, accountId: account.id });
          failure = undefined;
          break;
        } catch (reason) {
          failure = message(reason);
          if (!/database(?: table| schema)? is (?:locked|busy)|refresh is already in progress/i.test(failure)) break;
        }
      }
      await load();
      if (failure) setReadError(`Could not refresh account. ${failure}`);
    } finally {
      setRefreshingAccount(undefined);
    }
  }

  function showAdded(account: ProviderAccount) {
    ++request.current;
    setResult((previous) => {
      if (!previous) return previous;
      const exists = previous.accounts.some((item) => item.provider === account.provider && item.id === account.id);
      return {
        ...previous,
        accounts: exists ? previous.accounts : [...previous.accounts, { ...account, history: {} }],
        activeAccounts: { ...previous.activeAccounts, [account.provider]: account.id },
      };
    });
    onSourcesChanged();
    return result?.accounts.some((item) => item.provider === account.provider && item.id === account.id)
      ? "Account already connected." : "Account added.";
  }

  async function signIn(account?: ProviderAccount) {
    closeMenu();
    const attemptId = Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");
    const progress = new Channel<string>();
    progress.onmessage = (phase) => setLogin((current) => current?.attemptId === attemptId ? { attemptId, phase } : current);
    setLogin({ attemptId, phase: "start" });
    setError(undefined);
    setNotice(undefined);
    try {
      const signedIn = await invoke<ProviderAccount>("token_meter_login_account", { provider, accountId: account?.id, attemptId, progress });
      if (account) setNotice("Signed in.");
      else setNotice(showAdded(signedIn));
      setLogin(undefined);
      await refreshAccount(signedIn);
    } catch (reason) {
      const text = message(reason);
      if (text === "Sign-in cancelled.") setNotice(text);
      else setError(text);
    } finally {
      setLogin(undefined);
    }
  }

  async function connectFolder(provider: "codex" | "claude") {
    setBusy(true);
    setFolderFeedback(undefined);
    try {
      const dataDir = await pickDirectory();
      if (dataDir) {
        const account = await invoke<ProviderAccount>("token_meter_connect_account", { provider, dataDir });
        setFolderFeedback({ text: showAdded(account) });
        await refreshAccount(account);
      }
    } catch (reason) {
      setFolderFeedback({ text: message(reason), error: true });
    } finally {
      setBusy(false);
    }
  }

  async function removeAccount(account: ProviderAccount) {
    closeMenu();
    if (!window.confirm(`Remove ${accountName(account)} from TokenMeter? Its folder and files will be kept.`)) return;
    setBusy(true);
    setNotice(undefined);
    setError(undefined);
    try {
      await invoke("token_meter_remove_account", { provider: account.provider, accountId: account.id });
      ++request.current;
      setResult((previous) => previous && ({
        ...previous,
        accounts: previous.accounts.filter((item) => item.provider !== account.provider || item.id !== account.id),
      }));
      onSourcesChanged();
    } catch (reason) {
      setError(message(reason));
    } finally {
      setBusy(false);
    }
  }

  function toggleMenu(name: "accounts" | "manage", button: HTMLButtonElement) {
    if (blocked) return;
    menuTrigger.current = button;
    setMenu(menu === name ? undefined : name);
  }

  const canAdd = provider !== "antigravity";
  const compare = accounts.length > 1;
  const canManage = selected && selected.id !== "default" && selected.id !== "cli" && !selected.remoteDevice;
  const live = selected && !selected.remoteDevice && (provider !== "antigravity" || selected.id === "cli");
  const accountError = selected?.error ?? readError;

  return <section className="tm-limits-section" aria-labelledby="tm-limits-title">
    <div className="tm-card tm-limits">
      <header>
        <Gauge size={16} weight="bold" aria-hidden="true" />
        <h3 id="tm-limits-title">{name} {provider === "claude" ? "activity" : "limits"}</h3>
        <span role="status">{pendingAccount ? "Refreshing account…" : updated ? `${live && !selected.error ? "Updated" : "Last checked"} ${time.format(new Date(updated))}` : refreshing ? "Updating…" : ""}</span>
      </header>
      <div className="tm-account-controls">
        {source === "all" && <div className="tm-account-tabs" role="group" aria-label="Limit provider">{providers.map(([id, label]) =>
          <button key={id} type="button" className={id === provider ? "selected" : ""} aria-pressed={id === provider} onClick={() => { setTab(id); closeMenu(false); setError(undefined); setNotice(undefined); }}>{label}</button>)}</div>}
        <div ref={accountActions} className="tm-account-actions" onKeyDown={(event) => {
          if (event.key === "Escape" && menu) {
            event.preventDefault();
            closeMenu();
          }
        }} onBlur={(event) => {
          if (menu && event.relatedTarget && !event.currentTarget.contains(event.relatedTarget)) closeMenu(false);
        }}>
          {selected && (compare
            ? <button className="tm-button tm-account-picker" type="button" aria-label={`Switch account: ${accountName(selected)}`} aria-expanded={menu === "accounts"} aria-controls="tm-account-choices" aria-disabled={blocked} onClick={(event) => toggleMenu("accounts", event.currentTarget)}><span>{accountName(selected)}</span><CaretDown weight="bold" /></button>
            : <span className="tm-account-name">{accountName(selected)}</span>)}
          {compare && menu === "accounts" && <div id="tm-account-choices" className="tm-account-popover tm-account-list" role="group" aria-label={`${name} accounts`}>
            <div className="tm-account-columns" aria-hidden="true"><span>Account</span><span>{provider === "claude" ? "5h tokens" : "5h left"}</span><span>{provider === "claude" ? "7d tokens" : "7d left"}</span></div>
            {accounts.map((account) => {
              const current = account.id === selected?.id;
              const detail = accountDetail(account, formatDate);
              return <button key={account.id} type="button" className="tm-account-columns tm-account-row" aria-current={current ? "true" : undefined} aria-disabled={blocked} onClick={() => void selectAccount(account)}>
                <span className="tm-account-row-name"><Check aria-hidden="true" weight="bold" style={{ visibility: current ? "visible" : "hidden" }} /><span><strong>{accountName(account)}</strong>{detail && <small>{detail}</small>}</span></span>
                <span><span className="tm-sr-only">5 hours </span>{accountReading(account, 300, formatTokens)}</span>
                <span><span className="tm-sr-only">7 days </span>{accountReading(account, 10080, formatTokens)}</span>
              </button>;
            })}
          </div>}
          {canManage && <button className="tm-icon-button" type="button" aria-label={`Options for ${accountName(selected)}`} aria-expanded={menu === "manage"} aria-controls="tm-account-options" disabled={blocked || !!refreshingAccount} onClick={(event) => toggleMenu("manage", event.currentTarget)}><DotsThree weight="bold" /></button>}
          {canManage && menu === "manage" && <div id="tm-account-options" className="tm-account-popover tm-account-options">
            {selected.managed && canAdd && <button type="button" className="tm-button" onClick={() => void signIn(selected)}>Sign in again</button>}
            <button type="button" className="tm-button" onClick={() => void removeAccount(selected)}>Remove from TokenMeter</button>
          </div>}
          {canAdd && <button type="button" className="tm-button" disabled={!result || blocked || !!refreshingAccount} onClick={() => void signIn()}><Plus weight="bold" />Add account</button>}
        </div>
      </div>
      {advancedActions && createPortal(<>
        {folderFeedback && <p className={folderFeedback.error ? "tm-error" : undefined} role={folderFeedback.error ? "alert" : "status"}>{folderFeedback.text}</p>}
        <button type="button" className="tm-button" disabled={blocked || !!refreshingAccount} onClick={() => void connectFolder("codex")}><Folder weight="bold" />Connect existing Codex folder</button>
        <button type="button" className="tm-button" disabled={blocked || !!refreshingAccount} onClick={() => void connectFolder("claude")}><Folder weight="bold" />Connect existing Claude Code folder</button>
      </>, advancedActions)}
      {login && <div className="tm-account-meta tm-actions">
        <span role="status">{login.phase === "start" ? "Opening sign-in…" : login.phase === "browser" ? "Complete sign-in in your browser, then return here." : "Checking the account…"}</span>
        {login.phase !== "start" && <button type="button" className="tm-button" onClick={() => void invoke("token_meter_cancel_account_login", { attemptId: login.attemptId }).catch((reason) => setError(message(reason)))}>Cancel sign-in</button>}
      </div>}
      {notice && <p className="tm-account-meta" role="status">{notice}</p>}
      {selectedDetail && <p className="tm-account-meta">{selectedDetail}</p>}
      {provider === "claude" && selected ? <div className="tm-limit-grid">
        <div><p className="tm-label">Authentication</p><strong>{selected.error ? "Status unavailable" : selected.claude ? selected.claude.loggedIn ? "Signed in" : "Signed out" : "Checking status…"}</strong><small title={selected.claude?.configDirectory ?? selected.dataDir}>{selected.claude?.configDirectory ?? selected.dataDir}</small>{selected.claude?.loginExpiresAt && <small>Expires {formatDate(selected.claude.loginExpiresAt, true)}</small>}</div>
        <div><p className="tm-label">5 hour activity</p><strong>{formatTokens(selected.activity?.fiveHour ?? "0")} tokens</strong></div>
        <div><p className="tm-label">7 day activity</p><strong>{formatTokens(selected.activity?.weekly ?? "0")} tokens</strong></div>
      </div> : provider !== "claude" && <QuotaReadings account={selected} provider={provider} pending={pendingAccount} now={now} formatDate={formatDate} />}
      {error && <p className="tm-account-error" role="alert">{error}</p>}
      {accountError && <div className="tm-account-error tm-actions"><span role="status">{accountError}</span>
        <button className="tm-button" type="button" disabled={blocked || refreshing || !!refreshingAccount} onClick={() => void (live ? refreshAccount(selected) : refresh())}>Retry refresh</button>
      </div>}
    </div>
    {previousReadings && <details className="tm-details tm-limit-history">
      <summary><CaretRight size={12} weight="bold" aria-hidden="true" />Previous CLI readings</summary>
      <div className="tm-details-content">
        {previousReadings.limits?.fetchedAt && <p className="tm-account-meta">Last checked {formatDate(previousReadings.limits.fetchedAt, true)}</p>}
        <QuotaReadings account={previousReadings} provider="antigravity" now={now} formatDate={formatDate} />
        {Object.entries(previousReadings.history).map(([key, samples]) => {
          const label = previousReadings.limits?.windows.find((window) => window.key === key)?.label;
          return <details className="tm-details tm-limit-history" key={key}>
            <summary><CaretRight size={12} weight="bold" aria-hidden="true" />{label ? `${label} 7 day limit history` : "7 day limit history"}</summary>
            <WeeklyHistory samples={samples} now={now} />
          </details>;
        })}
      </div>
    </details>}
    {selected && selected.id !== "cli" && provider !== "claude" && (weeklyWindows.length > 0 ? weeklyWindows : provider === "codex" ? [{ key: "weekly", label: "7 days" }] : []).map((window) =>
      <details className="tm-details tm-limit-history" key={`${selected.id}:${window.key}`}>
        <summary><CaretRight size={12} weight="bold" aria-hidden="true" />{provider === "antigravity" ? `${window.label} 7 day limit history` : "7 day limit history"}</summary>
        <WeeklyHistory samples={selected.history[window.key] ?? []} now={now} />
      </details>)}
  </section>;
}

function QuotaReadings({ account, provider, pending, now, formatDate }: {
  account?: ProviderAccount;
  provider: "codex" | "antigravity";
  pending?: boolean;
  now: number;
  formatDate: (value?: Timestamp, short?: boolean) => string;
}) {
  const windows = account?.limits?.windows ?? [];
  const credits = account?.limits?.resetCredits;
  const groups = new Map<string, LimitWindow[]>();
  for (const window of windows) {
    const group = provider === "antigravity" ? window.label : "";
    const entries = groups.get(group);
    if (entries) entries.push(window);
    else groups.set(group, [window]);
  }
  if (groups.size === 0) groups.set("", []);
  return Array.from(groups, ([group, entries]) => (
    <div className="tm-quota-group" key={group}>
      {group && <h4>{group}</h4>}
      <div className="tm-limit-grid">
        {entries.sort((a, b) => a.durationMinutes - b.durationMinutes).map((window) => {
          const remaining = remainingLimitPercent(window.usedPercent);
          const label = group ? (window.durationMinutes === 300 ? "5 hours" : "7 days") : window.label;
          return <div key={window.key}>
            <p className="tm-label">{label}</p><div className="tm-limit-value"><strong>{remaining}% left</strong></div>
            <progress className={remaining <= 10 ? "warning" : remaining <= 30 ? "violet" : ""} aria-label={`${group ? `${group}, ` : ""}${label} remaining`} max="100" value={remaining} />
            {window.resetsAt && <small>{formatDate(window.resetsAt, true)}<br />Resets in {resetCountdown(window.resetsAt, now)}</small>}
          </div>;
        })}
        {entries.length === 0 && <div className="tm-unavailable"><small>{pending ? "Checking limits…" : "Limit readings are unavailable."}</small></div>}
        {provider === "codex" && <div><p className="tm-label">Reset credits</p>{credits ? <>
          <strong>{credits.availableCount} available</strong>
          <small>{credits.expirations.slice(0, credits.availableCount).map((value, index) =>
            <span key={`${value}-${index}`}>Expires {formatDate(value, true)}</span>)}</small>
        </> : <small>Unavailable</small>}</div>}
      </div>
    </div>
  ));
}

function accountName(account: ProviderAccount) {
  if (account.email) return account.email;
  if (account.id === "default" && account.label === "Default") {
    return "System default";
  }
  return account.label;
}

function accountDetail(account: ProviderAccount, formatDate: (value?: Timestamp, short?: boolean) => string) {
  const details = [account.workspaceName, account.planType];
  if (account.remoteDevice) details.push(`From ${account.remoteDevice}`);
  else if (account.id === "default" && account.provider !== "antigravity" && accountName(account) !== "System default") details.push("System default");
  if (account.remoteDevice || (account.provider === "antigravity" && account.id !== "cli") || account.error) {
    if (account.limits?.fetchedAt) details.push(`Last checked ${formatDate(account.limits.fetchedAt, true)}`);
  }
  if (account.error) details.push("Refresh failed");
  else if (account.claude && !account.claude.loggedIn) details.push("Signed out");
  return details.filter(Boolean).join(" / ");
}

function accountReading(account: ProviderAccount, duration: number, formatTokens: (value: string) => string) {
  if (account.provider === "claude") {
    const value = duration === 300 ? account.activity?.fiveHour : account.activity?.weekly;
    return value == null ? "—" : formatTokens(value);
  }
  const windows = account.limits?.windows.filter((window) => window.durationMinutes === duration) ?? [];
  if (!windows.length) return "—";
  const values = windows.map((window) => remainingLimitPercent(window.usedPercent));
  const low = Math.min(...values);
  const high = Math.max(...values);
  return low === high ? `${low}%` : `${low}–${high}%`;
}
