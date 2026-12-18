import { CaretRight, Gauge } from "@phosphor-icons/react";
import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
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
  syncKey?: string;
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
  antigravityActiveLoginId: string;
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

export function ProviderLimitsPanel({ source, revision, onSourcesChanged, formatTokens, formatDate }: {
  source: "all" | Provider;
  revision: number;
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
  const [managing, setManaging] = useState(false);
  const [busy, setBusy] = useState(false);
  const [login, setLogin] = useState<{ provider: Provider; accountId: string }>();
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
        setError(undefined);
      }
    } catch (reason) {
      if (mounted.current && query === request.current) setError(message(reason));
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
    if (!refreshRequest.current) void load();
  }, [load, revision]);

  useEffect(() => {
    mounted.current = true;
    function poll() {
      if (document.visibilityState === "visible") void refresh();
    }
    poll();
    document.addEventListener("visibilitychange", poll);
    const timer = window.setInterval(poll, 60_000);
    const clock = window.setInterval(() => setNow(Date.now()), 15_000);
    return () => {
      window.clearInterval(timer);
      window.clearInterval(clock);
      document.removeEventListener("visibilitychange", poll);
      mounted.current = false;
    };
  }, [refresh]);

  const accounts = result?.accounts.filter((account) => account.provider === provider) ?? [];
  const selected = accounts.find((account) => account.id === (result?.activeAccounts[provider] ?? "default")) ?? accounts[0];
  const commandArgs = { provider, accountId: selected?.id };
  const updated = selected?.limits?.fetchedAt ?? selected?.fetchedAt;
  const windows = selected?.limits?.windows ?? [];
  const weeklyWindows = windows.filter((window) => window.durationMinutes === 10080);
  const activeLogin = selected && selected.id === result?.antigravityActiveLoginId;
  const credits = selected?.limits?.resetCredits;

  async function mutate(command: string, args: Record<string, unknown>, scan = false) {
    setBusy(true);
    try {
      const response = await invoke<ProviderAccount>(command, args);
      await load();
      if (scan) onSourcesChanged();
      return response;
    } catch (reason) {
      setError(message(reason));
      return undefined;
    } finally {
      setBusy(false);
    }
  }

  async function signIn(args: { provider: Provider; accountId: string }) {
    setLogin(args);
    setError(undefined);
    try {
      await invoke("token_meter_login_account", args);
      await load(true);
    } catch (reason) {
      setError(message(reason));
    } finally {
      setLogin(undefined);
    }
  }

  return <section className="tm-limits-section" aria-labelledby="tm-limits-title">
    <div className="tm-card tm-limits">
      <header>
        <Gauge size={16} weight="bold" aria-hidden="true" />
        <h3 id="tm-limits-title">{name} {provider === "claude" ? "activity" : "limits"}</h3>
        <span role="status">{refreshing ? "Updating…" : updated ? `Updated ${time.format(new Date(updated))}` : ""}</span>
      </header>
      <div className="tm-account-controls">
        {source === "all" && <div className="tm-account-tabs" role="group" aria-label="Limit provider">{providers.map(([id, label]) =>
          <button key={id} type="button" className={id === provider ? "selected" : ""} aria-pressed={id === provider} onClick={() => setTab(id)}>{label}</button>)}</div>}
        <label className="tm-account-select"><span className="tm-sr-only">Account</span><select aria-label="Account" value={selected?.id ?? ""} disabled={!accounts.length || busy} onChange={(event) => void mutate("token_meter_select_account", { provider, accountId: event.target.value })}>
          {!accounts.length && <option value="">No accounts</option>}
          {accounts.map((account) => <option key={account.id} value={account.id}>{account.label}{account.remoteDevice ? ` (from ${account.remoteDevice})` : ""}</option>)}
        </select></label>
        <button type="button" className="tm-button" aria-expanded={managing} aria-controls="tm-account-manager" disabled={!result} onClick={() => setManaging(!managing)}>Manage accounts</button>
      </div>
      {selected?.remoteDevice && <p className="tm-account-meta">Read-only account from {selected.remoteDevice}</p>}
      {selected && !selected.remoteDevice && (selected.email || selected.planType) && <p className="tm-account-meta">{[selected.email, selected.planType].filter(Boolean).join(" / ")}</p>}
      {provider === "antigravity" && selected && !selected.remoteDevice && <div className="tm-account-meta">
        {activeLogin ? <span>Bound to the active Antigravity CLI login</span> : <button type="button" className="tm-button" disabled={busy} onClick={async () => {
          await mutate("token_meter_set_antigravity_active_login", { accountId: selected.id });
          await refresh();
        }}>Bind active CLI login</button>}
      </div>}
      {managing && <div id="tm-account-manager">
        <AccountManager key={`${provider}:${selected?.id}`} provider={provider} account={selected} busy={busy || !!login} mutate={mutate} signIn={signIn} />
      </div>}
      {login && <div className="tm-account-meta tm-actions">
        <span>Complete sign-in in your browser.</span>
        <button type="button" className="tm-button" onClick={() => void invoke("token_meter_cancel_account_login", login).catch((reason) => setError(message(reason)))}>Cancel login</button>
      </div>}
      {provider === "claude" && selected ? <div className="tm-limit-grid">
        <div><p className="tm-label">Authentication</p><strong>{selected.claude ? selected.claude.loggedIn ? "Signed in" : "Signed out" : "Status unavailable"}</strong><small title={selected.claude?.configDirectory ?? selected.dataDir}>{selected.claude?.configDirectory ?? selected.dataDir}</small>{selected.claude?.loginExpiresAt && <small>Expires {formatDate(selected.claude.loginExpiresAt, true)}</small>}</div>
        <div><p className="tm-label">5 hour activity</p><strong>{formatTokens(selected.activity?.fiveHour ?? "0")} tokens</strong></div>
        <div><p className="tm-label">7 day activity</p><strong>{formatTokens(selected.activity?.weekly ?? "0")} tokens</strong></div>
      </div> : provider !== "claude" && <div className={`tm-limit-grid${provider === "antigravity" ? " tm-antigravity-limits" : ""}`}>
        {windows.map((window) => {
          const remaining = remainingLimitPercent(window.usedPercent);
          const period = window.durationMinutes === 300 ? "5 hours" : "7 days";
          const label = provider === "codex" ? window.label : `${window.label} / ${period}`;
          return <div key={window.key}>
            <p className="tm-label">{label}</p><div className="tm-limit-value"><strong>{remaining}% left</strong></div>
            <progress className={remaining <= 10 ? "warning" : remaining <= 30 ? "violet" : ""} aria-label={`${label} remaining`} max="100" value={remaining} />
            {window.resetsAt && <small>{formatDate(window.resetsAt, true)}<br />Resets in {resetCountdown(window.resetsAt, now)}</small>}
          </div>;
        })}
        {windows.length === 0 && <div className="tm-unavailable"><small>{provider === "antigravity" && !activeLogin ? "Bind the CLI login after signing in to Antigravity." : "Limit readings are unavailable."}</small></div>}
        {provider === "codex" && <div><p className="tm-label">Reset credits</p>{credits ? <>
          <strong>{credits.availableCount} available</strong>
          <small>{credits.expirations.slice(0, credits.availableCount).map((value, index) =>
            <span key={`${value}-${index}`}>Expires {formatDate(value, true)}</span>)}</small>
        </> : <small>Unavailable</small>}</div>}
      </div>}
      {(error || selected?.error) && <p className="tm-account-error" role="status">{error ?? selected?.error}</p>}
    </div>
    {selected && provider !== "claude" && (weeklyWindows.length > 0 ? weeklyWindows : provider === "codex" ? [{ key: "weekly", label: "7 days" }] : []).map((window) =>
      <details className="tm-details tm-limit-history" key={`${selected.id}:${window.key}`}>
        <summary><CaretRight size={12} weight="bold" aria-hidden="true" />{provider === "antigravity" ? `${window.label} 7 day limit history` : "7 day limit history"}</summary>
        <WeeklyHistory samples={selected.history[window.key] ?? []} now={now} />
      </details>)}
  </section>;
}

function AccountManager({ provider, account, busy, mutate, signIn }: {
  provider: Provider;
  account?: ProviderAccount;
  busy: boolean;
  mutate: (command: string, args: Record<string, unknown>, scan?: boolean) => Promise<ProviderAccount | undefined>;
  signIn: (args: { provider: Provider; accountId: string }) => Promise<void>;
}) {
  const [label, setLabel] = useState(account?.label ?? "");
  const [syncKey, setSyncKey] = useState(account?.syncKey ?? "");
  const [newLabel, setNewLabel] = useState("");
  const [newPath, setNewPath] = useState<string>();
  const [pickerError, setPickerError] = useState<string>();
  const args = { provider, accountId: account?.id };

  async function add(createManaged: boolean) {
    const profile = await mutate("token_meter_add_account", { provider, label: newLabel, dataDir: newPath, createManaged }, true);
    if (!profile) return;
    setNewLabel("");
    setNewPath(undefined);
    if (createManaged) await signIn({ provider, accountId: profile.id });
  }

  return <div className="tm-account-manager">
    {account && !account.remoteDevice && <>
      <form className="tm-account-form" onSubmit={(event) => {
        event.preventDefault();
        void mutate("token_meter_rename_account", { ...args, label });
      }}>
        <label>Account label<input type="text" maxLength={80} value={label} onChange={(event) => setLabel(event.target.value)} /></label>
        <button className="tm-button" type="submit" disabled={busy || !label.trim() || label === account.label}>Rename</button>
      </form>
      {provider !== "claude" && <form className="tm-account-form" onSubmit={(event) => {
        event.preventDefault();
        void mutate("token_meter_set_account_sync_key", { ...args, syncKey });
      }}>
        <label>Sync key<input type="text" maxLength={80} value={syncKey} onChange={(event) => setSyncKey(event.target.value)} /></label>
        <button className="tm-button" type="submit" disabled={busy || syncKey === (account.syncKey ?? "")}>Save key</button>
        {provider === "antigravity" && <small>Use the same key on each device for this Antigravity account.</small>}
      </form>}
      <div className="tm-actions">
        {provider !== "antigravity" && <button className="tm-button" type="button" disabled={busy} onClick={() => void signIn({ provider, accountId: account.id })}>Sign in</button>}
        {account.id !== "default" && <button className="tm-button" type="button" disabled={busy} onClick={() => {
          if (window.confirm(`Remove the profile “${account.label}” from TokenMeter? Its folder will be kept.`)) {
            void mutate("token_meter_remove_account", args, true);
          }
        }}>Remove profile</button>}
      </div>
    </>}
    <form className="tm-account-form" onSubmit={(event) => {
      event.preventDefault();
      if (provider === "antigravity" || newPath) void add(false);
    }}>
      <label>New profile label<input type="text" maxLength={80} value={newLabel} onChange={(event) => setNewLabel(event.target.value)} /></label>
      <button className="tm-button" type="button" disabled={busy} onClick={async () => {
        try {
          const directory = await pickDirectory();
          if (directory) setNewPath(directory);
          setPickerError(undefined);
        } catch (reason) { setPickerError(message(reason)); }
      }}>{provider === "antigravity" ? "Choose brain folder" : "Choose existing folder"}</button>
      {newPath && <small title={newPath}>{newPath}</small>}
      {pickerError && <small role="alert">{pickerError}</small>}
      <div className="tm-actions">
        <button className="tm-button tm-primary" type="submit" disabled={busy || !newLabel.trim() || (provider !== "antigravity" && !newPath)}>{newPath ? "Connect profile" : "Add profile"}</button>
        {provider !== "antigravity" && !newPath && <button className="tm-button tm-primary" type="button" disabled={busy || !newLabel.trim()} onClick={() => void add(true)}>Create and sign in</button>}
      </div>
    </form>
  </div>;
}
