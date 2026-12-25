// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useEffect, useState } from "react";
import { Copy, Trash2, UserPlus } from "lucide-react";
import { apiError, http, toast } from "../api/client";
import { Badge, Button, Field, Label, Select, TerminalPane } from "../ui/kit";
import { confirmThen, del } from "../ui/confirm";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { Table } from "../ui/Table";
import "./Access.css";

type ConsoleUser = {
  username: string;
  role: string;
  tenant_id?: string;
  level: number;
  disabled: boolean;
  created_by?: string | null;
  created_at?: string | null;
  kind: "bootstrap" | "user";
};

type RevokedToken = { jti: string; revoked_by?: string | null; revoked_at: string };

const ROLES = [
  { id: "viewer", label: "Viewer", level: 0, hint: "Read-only inventory and metrics" },
  { id: "operator", label: "Operator", level: 1, hint: "Volumes, snapshots and daily operations" },
  { id: "admin", label: "Admin", level: 2, hint: "Users, tokens and governance" },
] as const;

function roleBadge(role: string) {
  return role === "admin" ? "warning" : role === "operator" ? "info" : "neutral";
}

export default function Access() {
  const [users, setUsers] = useState<ConsoleUser[] | undefined>(undefined);
  const [usersErr, setUsersErr] = useState(false);
  const [usersBusy, setUsersBusy] = useState(false);
  const [newUser, setNewUser] = useState("");
  const [newPass, setNewPass] = useState("");
  const [newRole, setNewRole] = useState("operator");
  const [newTenant, setNewTenant] = useState("");
  const [createBusy, setCreateBusy] = useState(false);

  const [subject, setSubject] = useState("veyron");
  const [role, setRole] = useState("operator");
  const [ttl, setTtl] = useState("3600");
  const [result, setResult] = useState<any>(null);
  const [busy, setBusy] = useState(false);
  const ttlNum = +ttl;
  const ttlInvalid = ttl.trim() === "" || Number.isNaN(ttlNum) || ttlNum < 60 || ttlNum > 7776000;
  const subjectInvalid = subject.trim() === "";
  const createInvalid =
    newUser.trim() === "" || newPass.length < 8 || !/^[A-Za-z0-9._-]+$/.test(newUser.trim());
  const tenantTrim = newTenant.trim();
  const tenantInvalid = tenantTrim !== "" && !/^[A-Za-z0-9._-]{1,64}$/.test(tenantTrim);

  const [revoked, setRevoked] = useState<RevokedToken[] | undefined>(undefined);
  const [revokedErr, setRevokedErr] = useState(false);
  const [revokeId, setRevokeId] = useState("");

  const loadRevoked = async () => {
    try {
      const r = await http.get("/auth/tokens/revoked");
      setRevoked(Array.isArray(r.data) ? r.data : []);
      setRevokedErr(false);
    } catch (e) {
      setRevokedErr(true);
      setRevoked(undefined);
      toast(apiError(e), "err");
    }
  };

  const revoke = (jti: string) =>
    confirmThen(
      {
        title: `Revoke token ${jti}?`,
        message: "Anything using this token is refused from now on. This cannot be undone.",
        confirmLabel: "Revoke token",
        danger: true,
      },
      async () => {
        try {
          await http.post(`/auth/tokens/${encodeURIComponent(jti)}/revoke`);
          toast("token revoked", "ok");
          setRevokeId("");
          await loadRevoked();
        } catch (e) {
          toast(apiError(e), "err");
        }
      },
    );

  const loadUsers = async () => {
    setUsersBusy(true);
    setUsersErr(false);
    try {
      const r = await http.get("/auth/users");
      setUsers(Array.isArray(r.data) ? r.data : []);
    } catch (e) {
      setUsersErr(true);
      setUsers(undefined);
      toast(apiError(e), "err");
    } finally {
      setUsersBusy(false);
    }
  };

  useEffect(() => {
    // Kick off the initial load on mount; loadUsers sets its own busy/error flags synchronously
    // before the first await, which is what's flagged here — standard fetch-on-mount pattern.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    void loadUsers();
    void loadRevoked();
  }, []);

  const n = users?.length || 0;
  return (
    <ListPage
      className="at-stack"
      crumbs={navCrumbs("access")}
      eyebrow={null}
      title="Users and tokens"
      state={
        usersErr
          ? "Could not load console users. Retry, or check gateway sign-in."
          : usersBusy && users === undefined
            ? "Loading console users…"
            : `${n} console user${n === 1 ? "" : "s"}. Manage roles and issue service tokens.`
      }
    >
      <Table
        soundings
        panelTitle="Console users"
        panelExtra={
          <button
            type="button"
            className="at-btn compact"
            disabled={usersBusy}
            onClick={() => void loadUsers()}
          >
            Refresh
          </button>
        }
        rows={users}
        error={usersErr}
        onRetry={() => void loadUsers()}
        empty="No users yet. Create one below."
        rowKey={(u) => `${u.kind}:${u.username}`}
        cols={[
          {
            h: "User",
            f: (u) => (
              <span className="mono">
                {u.username}
                {u.kind === "bootstrap" ? " · bootstrap" : ""}
              </span>
            ),
            mono: true,
          },
          {
            h: "Role",
            f: (u) => (
              <Badge kind={roleBadge(u.role)} className="normal-case">
                {u.role}
              </Badge>
            ),
          },
          {
            h: "Tenant",
            f: (u) => <span className="mono">{u.tenant_id ?? "global"}</span>,
            mono: true,
          },
          { h: "Level", f: (u) => u.level },
          {
            h: "Status",
            f: (u) =>
              u.disabled ? (
                <Badge kind="danger">disabled</Badge>
              ) : (
                <Badge kind="success">active</Badge>
              ),
          },
        ]}
        actions={(u) =>
          u.kind === "bootstrap" ? (
            <span className="text-xs text-muted-foreground">env</span>
          ) : (
            <div className="flex gap-1 items-center justify-end">
              <Select
                aria-label={`Role for ${u.username}`}
                className="ac-role-select"
                value={u.role}
                onChange={async (e) => {
                  try {
                    await http.put(`/auth/users/${encodeURIComponent(u.username)}`, {
                      role: e.target.value,
                    });
                    toast("role updated", "ok");
                    await loadUsers();
                  } catch (err) {
                    toast(apiError(err), "err");
                  }
                }}
              >
                {ROLES.map((r) => (
                  <option key={r.id} value={r.id}>
                    {r.label}
                  </option>
                ))}
              </Select>
              <button
                type="button"
                className="at-btn compact"
                title="Delete user"
                aria-label={`Delete user ${u.username}`}
                onClick={() =>
                  del(`user ${u.username}`, async () => {
                    try {
                      await http.delete(`/auth/users/${encodeURIComponent(u.username)}`);
                      toast("user deleted", "ok");
                      await loadUsers();
                    } catch (err) {
                      toast(apiError(err), "err");
                    }
                  })
                }
              >
                <Trash2 size={13} aria-hidden />
              </button>
            </div>
          )
        }
      />

      <div className="ac-pair">
        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Create user</h2>
          </div>
          <div className="at-form-grid ac-form">
            <div>
              <Label htmlFor="ac-username">Username</Label>
              <Field
                id="ac-username"
                value={newUser}
                onChange={(e) => setNewUser(e.target.value)}
                placeholder="ops"
                autoComplete="off"
              />
            </div>
            <div>
              <Label htmlFor="ac-password">Password</Label>
              <Field
                id="ac-password"
                type="password"
                value={newPass}
                onChange={(e) => setNewPass(e.target.value)}
                placeholder="at least 8 characters"
                autoComplete="new-password"
              />
            </div>
            <div>
              <Label>Privilege level</Label>
              <div className="at-select-grid" role="radiogroup" aria-label="Privilege level">
                {ROLES.map((r) => (
                  <button
                    key={r.id}
                    type="button"
                    role="radio"
                    aria-checked={newRole === r.id}
                    className={`at-select-tile${newRole === r.id ? " on" : ""}`}
                    onClick={() => setNewRole(r.id)}
                  >
                    <span className="at-select-title">{r.label}</span>
                    <span className="at-select-hint">Level {r.level}. {r.hint}</span>
                  </button>
                ))}
              </div>
            </div>
            <div>
              <Label htmlFor="ac-tenant">Tenant (optional)</Label>
              <Field
                id="ac-tenant"
                value={newTenant}
                onChange={(e) => setNewTenant(e.target.value)}
                placeholder="global"
                autoComplete="off"
              />
              <div className="text-xs text-muted-foreground mt-1">
                Leave empty for the platform (global) tenant. Viewers and operators in another tenant see only
                that tenant's resources; admins stay cross-tenant.
              </div>
              {tenantInvalid && (
                <div className="text-xs text-danger mt-1">
                  Tenant ids use letters, numbers, dot, underscore or hyphen (up to 64).
                </div>
              )}
            </div>
            {createInvalid && newUser.trim() !== "" && (
              <div className="text-xs text-danger">
                Usernames use letters, numbers, dot, underscore or hyphen. Passwords need 8 or more characters.
              </div>
            )}
            <div>
              <Button
                variant="primary"
                loading={createBusy}
                disabled={createInvalid || tenantInvalid}
                onClick={async () => {
                  setCreateBusy(true);
                  try {
                    await http.post("/auth/users", {
                      username: newUser.trim(),
                      password: newPass,
                      role: newRole,
                      ...(tenantTrim !== "" ? { tenant_id: tenantTrim } : {}),
                    });
                    toast(`user ${newUser.trim()} created`, "ok");
                    setNewUser("");
                    setNewPass("");
                    setNewRole("operator");
                    setNewTenant("");
                    await loadUsers();
                  } catch (e) {
                    toast(apiError(e), "err");
                  } finally {
                    setCreateBusy(false);
                  }
                }}
              >
                <UserPlus size={14} /> Create user
              </Button>
            </div>
          </div>
        </div>

        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Privilege levels</h2>
          </div>
          {ROLES.map((r) => (
            <div key={r.id} className="at-list-row">
              <div className="ac-role">
                <div className="ac-role-name">{r.label}</div>
                <div className="ac-note">{r.hint}</div>
              </div>
              <Badge kind={roleBadge(r.id)}>{`level ${r.level}`}</Badge>
            </div>
          ))}
          <div className="at-list-row">
            <p className="ac-note">
              The bootstrap <code className="mono">admin</code> account takes its password from the gateway
              environment and is always level 2. Users you create sign in with their own password.
            </p>
          </div>
        </div>
      </div>

      <div className="ac-pair">
        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Issue token</h2>
          </div>
          <div className="at-form-grid ac-form">
            <div>
              <Label htmlFor="ac-subject">Subject (service account)</Label>
              <Field id="ac-subject" value={subject} onChange={(e) => setSubject(e.target.value)} placeholder="veyron" />
              {subjectInvalid && <div className="text-xs text-danger mt-1">Subject is required.</div>}
            </div>
            <div>
              <Label>Role</Label>
              <div className="at-select-grid" role="radiogroup" aria-label="Token role">
                {ROLES.map((r) => (
                  <button
                    key={r.id}
                    type="button"
                    role="radio"
                    aria-checked={role === r.id}
                    className={`at-select-tile${role === r.id ? " on" : ""}`}
                    onClick={() => setRole(r.id)}
                  >
                    <span className="at-select-title">{r.label}</span>
                    <span className="at-select-hint">{r.hint}</span>
                  </button>
                ))}
              </div>
            </div>
            <div>
              <Label htmlFor="ac-ttl">Lifetime in seconds (60 to 7776000)</Label>
              <Field id="ac-ttl" type="number" min={60} value={ttl} onChange={(e) => setTtl(e.target.value)} />
              {ttlInvalid && (
                <div className="text-xs text-danger mt-1">Must be between 60 and 7,776,000 seconds.</div>
              )}
            </div>
            <div>
              <Button
                variant="primary"
                loading={busy}
                disabled={subjectInvalid || ttlInvalid}
                onClick={async () => {
                  setBusy(true);
                  try {
                    const r = await http.post("/auth/tokens", {
                      subject,
                      role,
                      ttl_secs: ttlNum,
                    });
                    setResult(r.data);
                    toast("token minted", "ok");
                  } catch (e) {
                    toast(apiError(e), "err");
                  } finally {
                    setBusy(false);
                  }
                }}
              >
                Mint token
              </Button>
            </div>
          </div>
        </div>

        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Token</h2>
          </div>
          <div className="ac-result">
            {result ? (
              <div className="ac-token">
                <div className="flex gap-2 flex-wrap">
                  <Badge kind="info" className="normal-case">
                    subject: {result.subject}
                  </Badge>
                  <Badge kind="info" className="normal-case">
                    role: {result.role}
                  </Badge>
                  <Badge kind="neutral" className="normal-case">level: {result.level}</Badge>
                  <Badge kind="neutral" className="normal-case">expires: {result.expires_at}</Badge>
                </div>
                <TerminalPane title="Bearer token">
                  <span className="term-str">{result.token}</span>
                </TerminalPane>
                <div className="flex justify-end gap-2">
                  {result.jti && (
                    <button type="button" className="at-btn compact" onClick={() => void revoke(result.jti)}>
                      Revoke this token
                    </button>
                  )}
                  <button
                    type="button"
                    className="at-btn compact"
                    onClick={() => {
                      navigator.clipboard.writeText(result.token);
                      toast("copied", "ok");
                    }}
                  >
                    <Copy size={13} aria-hidden /> Copy
                  </button>
                </div>
                <p className="ac-note">
                  Send it as <code className="at-terminal-inline">Authorization: Bearer &lt;token&gt;</code>, or paste
                  it under Auth token in the account menu.
                </p>
              </div>
            ) : (
              <p className="ac-note">Mint a token to see it here.</p>
            )}
          </div>
        </div>
      </div>

      <div className="at-panel">
        <div className="at-panel-bar">
          <h2 className="at-caption">Revoke a token</h2>
        </div>
        <div className="at-form-grid ac-form">
          <div>
            <Label htmlFor="ac-jti">Token ID (jti)</Label>
            <Field id="ac-jti" value={revokeId} onChange={(e) => setRevokeId(e.target.value)} autoComplete="off" />
            <div className="text-xs text-muted-foreground mt-1">
              The ID is in the token's jti claim and in the audit log entry for its issue.
            </div>
          </div>
          <div>
            <Button variant="danger" disabled={revokeId.trim() === ""} onClick={() => void revoke(revokeId.trim())}>
              Revoke token
            </Button>
          </div>
        </div>
      </div>

      <Table
        soundings
        panelTitle="Revoked tokens"
        rows={revoked}
        error={revokedErr}
        onRetry={() => void loadRevoked()}
        empty="No revoked tokens."
        rowKey={(t) => t.jti}
        cols={[
          { h: "Token ID", f: (t) => t.jti, mono: true },
          { h: "Revoked by", f: (t) => t.revoked_by || "—", mono: true },
          { h: "Revoked at", f: (t) => t.revoked_at },
        ]}
      />
    </ListPage>
  );
}
