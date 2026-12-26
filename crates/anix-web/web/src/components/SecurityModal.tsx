import { useCallback, useEffect, useState } from 'react';
import {
  Check,
  Copy,
  KeyRound,
  Laptop,
  Loader2,
  Plus,
  RefreshCw,
  Shield,
  ShieldCheck,
  Trash2,
  UserX,
  X,
} from 'lucide-react';
import {
  applyHivePolicy,
  createHiveInvite,
  fetchAuthSessions,
  fetchHiveCerts,
  fetchHivePolicy,
  revokeAuthSession,
  revokeHiveNode,
  type AclRuleDto,
  type CreateInviteResponseDto,
  type HiveCertsResponseDto,
  type HivePolicyResponseDto,
  type WebSessionRecordDto,
} from '../api';

import { copyTextToClipboard } from '../lib/clipboard';
import { splitDelimitedList } from '../lib/format';

export type SecurityTab = 'nodes' | 'policy' | 'sessions';

interface SecurityModalProps {
  open: boolean;
  initialTab?: SecurityTab;
  onClose: () => void;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

interface EditableRule {
  src: string;
  dst: string;
  allow: string;
  deny: string;
}

function toEditable(r: AclRuleDto): EditableRule {
  return {
    src: (r.src ?? []).join(', '),
    dst: (r.dst ?? []).join(', '),
    allow: (r.allow ?? []).join(', '),
    deny: (r.deny ?? []).join(', '),
  };
}

function splitCsv(s: string): string[] {
  return splitDelimitedList(s);
}

function fromEditable(e: EditableRule): AclRuleDto {
  return {
    src: splitCsv(e.src),
    dst: splitCsv(e.dst),
    allow: splitCsv(e.allow),
    deny: splitCsv(e.deny),
  };
}

function parseDeviceOs(ua?: string | null): string | null {
  if (!ua) return null;
  if (/iPhone|iPad|iPod/i.test(ua)) return 'iOS';
  if (/Android/i.test(ua)) return 'Android';
  if (/Macintosh|Mac OS X/i.test(ua)) return 'macOS';
  if (/Windows/i.test(ua)) return 'Windows';
  if (/Linux|X11/i.test(ua)) return 'Linux';
  return null;
}

function fmtDate(sec: number): string {
  if (!sec) return '-';
  try {
    return new Date(sec * 1000).toLocaleString([], {
      month: 'short',
      day: 'numeric',
      hour: '2-digit',
      minute: '2-digit',
    });
  } catch {
    return '-';
  }
}

const THREE_TIER_PRESET: EditableRule[] = [
  {
    src: 'tag:dev',
    dst: 'tag:dev, tag:builder',
    allow: 'cap:*, workbench:read, workbench:write',
    deny: '',
  },
  {
    src: 'tag:debug',
    dst: 'tag:dev',
    allow: 'cap:notify*',
    deny: '',
  },
];

export function SecurityModal({
  open,
  initialTab = 'nodes',
  onClose,
  onToast,
}: SecurityModalProps) {
  const [tab, setTab] = useState<SecurityTab>(initialTab);
  const [loading, setLoading] = useState(false);

  // Tab 1: Nodes, Certs & PQ Invite
  const [certs, setCerts] = useState<HiveCertsResponseDto | null>(null);
  const [inviteRole, setInviteRole] = useState<'admin' | 'worker' | 'readonly'>('worker');
  const [inviteTags, setInviteTags] = useState('builder');
  const [inviteUses, setInviteUses] = useState(1);
  const [minting, setMinting] = useState(false);
  const [minted, setMinted] = useState<CreateInviteResponseDto | null>(null);
  const [copiedCmd, setCopiedCmd] = useState(false);
  const [revokingNode, setRevokingNode] = useState<string | null>(null);

  // Tab 2: Cluster ACL Policy
  const [policyMeta, setPolicyMeta] = useState<HivePolicyResponseDto | null>(null);
  const [rules, setRules] = useState<EditableRule[]>([]);
  const [applyingPolicy, setApplyingPolicy] = useState(false);

  // Tab 3: Paired Browser Sessions
  const [sessions, setSessions] = useState<WebSessionRecordDto[]>([]);
  const [revokingSess, setRevokingSess] = useState<string | null>(null);

  const loadAll = useCallback(async () => {
    setLoading(true);
    try {
      const [c, p, s] = await Promise.all([
        fetchHiveCerts().catch(() => null),
        fetchHivePolicy().catch(() => null),
        fetchAuthSessions().catch(() => null),
      ]);
      if (c) setCerts(c);
      if (p) {
        setPolicyMeta(p);
        setRules((p.rules ?? []).map(toEditable));
      }
      if (s) setSessions(s.sessions ?? []);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    setTab(initialTab);
    setMinted(null);
    void loadAll();
  }, [open, initialTab, loadAll]);

  if (!open) return null;

  const handlePresetInvite = (role: 'admin' | 'worker' | 'readonly', tags: string) => {
    setInviteRole(role);
    setInviteTags(tags);
  };

  const handleMintTicket = async () => {
    setMinting(true);
    setMinted(null);
    try {
      const res = await createHiveInvite({
        role: inviteRole,
        tags: splitCsv(inviteTags),
        ttl_secs: 600,
        uses: Math.max(1, Math.min(100, inviteUses)),
      });
      setMinted(res);
      if (res.ok) {
        onToast(`Issued single-use PQ ticket (${inviteRole})`, 'success');
      } else {
        onToast(res.error || 'Failed creating invite ticket', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setMinting(false);
    }
  };

  const handleCopyTicket = () => {
    if (!minted?.join_cmd) return;
    void copyTextToClipboard(minted.join_cmd).then((ok) => {
      if (!ok) return;
      setCopiedCmd(true);
      window.setTimeout(() => setCopiedCmd(false), 1600);
    });
  };

  const handleRevokeNode = async (nodeId: string) => {
    if (!window.confirm(`Revoke Post-Quantum certificate for "${nodeId}"? This immediately blocks the node across the cluster.`)) {
      return;
    }
    setRevokingNode(nodeId);
    try {
      const res = await revokeHiveNode(nodeId);
      if (res.ok) {
        onToast(`Revoked ${nodeId} (CRL rev=${res.crl_rev})`, 'success');
        await loadAll();
      } else {
        onToast(res.error || 'Revoke failed', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setRevokingNode(null);
    }
  };

  const handleApplyPolicy = async () => {
    setApplyingPolicy(true);
    try {
      const payload = rules
        .map(fromEditable)
        .filter((r) => r.src.length > 0 && (r.allow.length > 0 || (r.deny?.length ?? 0) > 0));
      const res = await applyHivePolicy(payload);
      if (res.ok) {
        setPolicyMeta(res);
        setRules((res.rules ?? []).map(toEditable));
        const pushed = res.pushed_peers?.length ?? 0;
        onToast(`Signed cluster policy rev=${res.policy_rev} · pushed to ${pushed} peer(s)`, 'success');
      } else {
        onToast(res.error || 'Failed applying policy', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setApplyingPolicy(false);
    }
  };

  const handleRevokeSession = async (id: string) => {
    setRevokingSess(id);
    try {
      const res = await revokeAuthSession(id);
      if (res.ok) {
        onToast(id === 'all' ? 'Revoked all browser sessions' : `Revoked session ${id}`, 'success');
        const next = await fetchAuthSessions().catch(() => null);
        if (next) setSessions(next.sessions ?? []);
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setRevokingSess(null);
    }
  };

  const isCa = Boolean(certs?.is_ca);

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Cluster Security & Access"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="anix-modal" style={{ maxWidth: 740, width: '94vw' }}>
        <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <ShieldCheck size={16} />
            <span style={{ fontWeight: 600, fontSize: 14.5 }}>Cluster Security &amp; ACL</span>
            {certs?.cluster_fp && (
              <span
                style={{
                  fontFamily: 'var(--anix-font-family-code)',
                  fontSize: 11,
                  padding: '1px 6px',
                  borderRadius: 6,
                  background: 'var(--anix-alias-bg-layer-2)',
                  color: 'var(--anix-alias-label-tertiary)',
                }}
              >
                {certs.cluster_fp}
              </span>
            )}
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={() => void loadAll()}
              title="Refresh"
              aria-label="Refresh"
            >
              <RefreshCw size={14} className={loading ? 'spin' : undefined} />
            </button>
            <button type="button" className="anix-icon-btn" onClick={onClose} aria-label="Close">
              <X size={15} />
            </button>
          </div>
        </div>

        {/* Clean 3-tab bar */}
        <div
          style={{
            display: 'flex',
            gap: 6,
            padding: '8px 16px',
            borderBottom: '1px solid var(--anix-alias-border-l3)',
          }}
        >
          <button
            type="button"
            className={`anix-btn${tab === 'nodes' ? ' primary' : ''}`}
            onClick={() => setTab('nodes')}
            style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
          >
            <KeyRound size={13} />
            Nodes &amp; Invite
          </button>
          <button
            type="button"
            className={`anix-btn${tab === 'policy' ? ' primary' : ''}`}
            onClick={() => setTab('policy')}
            style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
          >
            <Shield size={13} />
            Cluster ACL{policyMeta?.policy_rev ? ` (rev ${policyMeta.policy_rev})` : ''}
          </button>
          <button
            type="button"
            className={`anix-btn${tab === 'sessions' ? ' primary' : ''}`}
            onClick={() => setTab('sessions')}
            style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
          >
            <Laptop size={13} />
            Browser Sessions ({sessions.length})
          </button>
        </div>

        <div
          className="anix-modal-body"
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: 14,
            maxHeight: '68vh',
            overflowY: 'auto',
          }}
        >
          {/* TAB 1: Nodes, Certs & PQ Invite */}
          {tab === 'nodes' && (
            <>
              {isCa ? (
                <div
                  style={{
                    padding: 12,
                    borderRadius: 10,
                    border: '1px solid var(--anix-alias-border-l3)',
                    background: 'var(--anix-alias-bg-layer-2)',
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 10,
                  }}
                >
                  <div style={{ fontWeight: 600, fontSize: 13 }}>
                    Issue Single-Use Post-Quantum Invite Ticket (ML-DSA-65 + ML-KEM-768)
                  </div>
                  <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                    <button
                      type="button"
                      className={`anix-btn${inviteRole === 'admin' && inviteTags === 'dev' ? ' primary' : ''}`}
                      style={{ fontSize: 11.5 }}
                      onClick={() => handlePresetInvite('admin', 'dev')}
                    >
                      Dev Agent (admin · tag:dev)
                    </button>
                    <button
                      type="button"
                      className={`anix-btn${inviteRole === 'worker' && inviteTags === 'builder' ? ' primary' : ''}`}
                      style={{ fontSize: 11.5 }}
                      onClick={() => handlePresetInvite('worker', 'builder')}
                    >
                      Builder (worker · tag:builder)
                    </button>
                    <button
                      type="button"
                      className={`anix-btn${inviteRole === 'worker' && inviteTags === 'debug' ? ' primary' : ''}`}
                      style={{ fontSize: 11.5 }}
                      onClick={() => handlePresetInvite('worker', 'debug')}
                    >
                      Debug / Feishu (worker · tag:debug)
                    </button>
                    <button
                      type="button"
                      className={`anix-btn${inviteRole === 'readonly' ? ' primary' : ''}`}
                      style={{ fontSize: 11.5 }}
                      onClick={() => handlePresetInvite('readonly', '')}
                    >
                      Readonly Viewer
                    </button>
                  </div>

                  <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
                    <select
                      className="anix-modal-input"
                      style={{ width: 120, height: 32, fontSize: 12.5 }}
                      value={inviteRole}
                      onChange={(e) =>
                        setInviteRole(e.target.value as 'admin' | 'worker' | 'readonly')
                      }
                    >
                      <option value="admin">admin</option>
                      <option value="worker">worker</option>
                      <option value="readonly">readonly</option>
                    </select>
                    <input
                      type="text"
                      className="anix-modal-input"
                      style={{ flex: 1, minWidth: 160, height: 32, fontSize: 12.5 }}
                      placeholder="Tags (comma-separated, e.g. builder, gpu)"
                      value={inviteTags}
                      onChange={(e) => setInviteTags(e.target.value)}
                    />
                    <input
                      type="number"
                      min={1}
                      max={100}
                      className="anix-modal-input"
                      style={{ width: 72, height: 32, fontSize: 12.5 }}
                      title="Max uses"
                      value={inviteUses}
                      onChange={(e) => setInviteUses(Number(e.target.value) || 1)}
                    />
                    <button
                      type="button"
                      className="anix-btn primary"
                      disabled={minting}
                      onClick={() => void handleMintTicket()}
                      style={{ height: 32, fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
                    >
                      {minting ? <Loader2 size={13} className="spin" /> : <Plus size={13} />}
                      Generate Ticket
                    </button>
                  </div>

                  {minted?.ok && minted.join_cmd && (
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: 8,
                        padding: '8px 10px',
                        borderRadius: 8,
                        background: 'var(--anix-alias-bg-layer-1)',
                        border: '1px solid var(--anix-alias-border-l3)',
                      }}
                    >
                      <code
                        style={{
                          fontFamily: 'var(--anix-font-family-code)',
                          fontSize: 11.5,
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        {minted.join_cmd}
                      </code>
                      <button
                        type="button"
                        className="anix-btn"
                        onClick={handleCopyTicket}
                        style={{ padding: '4px 8px', fontSize: 12, flexShrink: 0 }}
                      >
                        {copiedCmd ? <Check size={13} /> : <Copy size={13} />}
                        {copiedCmd ? 'Copied' : 'Copy'}
                      </button>
                    </div>
                  )}
                </div>
              ) : (
                <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-tertiary)' }}>
                  This node is a non-admin member ({certs?.local_cert?.role ?? 'worker'}). Switch to
                  any peer-equal <code>admin</code> node in the Cluster Trust Ring to issue invite
                  tickets or revoke certificates.
                </div>
              )}

              {/* Cluster Admin Trust Ring (leaderless peer-equal admins) */}
              {(certs?.admins ?? []).length > 0 && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      fontSize: 12.5,
                      fontWeight: 600,
                    }}
                  >
                    <span>Admin Trust Ring ({certs?.admins?.length ?? 0} peer-equal)</span>
                    {certs?.ring_epoch != null && (
                      <span
                        style={{
                          fontWeight: 400,
                          fontSize: 11.5,
                          color: 'var(--anix-alias-label-tertiary)',
                        }}
                      >
                        epoch={certs.ring_epoch}
                      </span>
                    )}
                  </div>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
                    {(certs?.admins ?? []).map((adm) => (
                      <span
                        key={adm.key_fp}
                        style={{
                          fontSize: 12,
                          padding: '3px 8px',
                          borderRadius: 6,
                          border: '1px solid var(--anix-alias-border-l3)',
                          background: 'var(--anix-alias-bg-layer-2)',
                        }}
                      >
                        <b>{adm.node_id}</b>{' '}
                        <code style={{ fontSize: 11, color: 'var(--anix-alias-label-tertiary)' }}>
                          {adm.key_fp}
                        </code>
                      </span>
                    ))}
                  </div>
                </div>
              )}

              {/* Issued Certificates List */}
              <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    fontSize: 12.5,
                    fontWeight: 600,
                  }}
                >
                  <span>
                    Locally Issued Certificates ({certs?.issued?.length ?? (certs?.local_cert ? 1 : 0)})
                  </span>
                  {certs?.crl_rev != null && (
                    <span style={{ fontWeight: 400, fontSize: 11.5, color: 'var(--anix-alias-label-tertiary)' }}>
                      CRL rev={certs.crl_rev} · revoked={certs.revoked_nodes?.length ?? 0}
                    </span>
                  )}
                </div>

                {(certs?.issued ?? []).length === 0 && certs?.local_cert && (
                  <div
                    style={{
                      padding: '8px 10px',
                      borderRadius: 8,
                      border: '1px solid var(--anix-alias-border-l3)',
                      fontSize: 12.5,
                    }}
                  >
                    <b>{certs.local_cert.node_id}</b> ({certs.local_cert.role}) ·{' '}
                    <code>{certs.local_cert.key_fp}</code>
                  </div>
                )}

                {(certs?.issued ?? []).map((rec) => {
                  const isSelf = rec.node_id === certs?.local_cert?.node_id;
                  return (
                    <div
                      key={rec.serial}
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: 10,
                        padding: '8px 10px',
                        borderRadius: 8,
                        border: '1px solid var(--anix-alias-border-l3)',
                        opacity: rec.revoked ? 0.55 : 1,
                      }}
                    >
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 2 }}>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                          <span style={{ fontWeight: 600, fontSize: 13 }}>
                            #{rec.serial} {rec.node_id}
                          </span>
                          <span
                            style={{
                              fontSize: 11,
                              padding: '1px 6px',
                              borderRadius: 6,
                              background: 'var(--anix-alias-bg-layer-2)',
                            }}
                          >
                            {rec.role}
                          </span>
                          {rec.tags.map((t) => (
                            <span
                              key={t}
                              style={{
                                fontSize: 11,
                                padding: '1px 6px',
                                borderRadius: 6,
                                background: 'var(--anix-alias-bg-layer-3)',
                              }}
                            >
                              tag:{t}
                            </span>
                          ))}
                          {rec.revoked && (
                            <span
                              style={{
                                fontSize: 11,
                                color: 'var(--anix-alias-state-error-primary)',
                                fontWeight: 600,
                              }}
                            >
                              REVOKED
                            </span>
                          )}
                        </div>
                        <div
                          style={{
                            fontFamily: 'var(--anix-font-family-code)',
                            fontSize: 11,
                            color: 'var(--anix-alias-label-tertiary)',
                          }}
                        >
                          {rec.key_fp} · issued {fmtDate(rec.issued_at)}
                        </div>
                      </div>

                      {isCa && !rec.revoked && !isSelf && (
                        <button
                          type="button"
                          className="anix-btn"
                          disabled={revokingNode === rec.node_id}
                          onClick={() => void handleRevokeNode(rec.node_id)}
                          style={{
                            fontSize: 12,
                            color: 'var(--anix-alias-state-error-primary)',
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 4,
                          }}
                        >
                          <UserX size={12} />
                          {revokingNode === rec.node_id ? 'Revoking…' : 'Revoke'}
                        </button>
                      )}
                    </div>
                  );
                })}
              </div>
            </>
          )}

          {/* TAB 2: Cluster-Wide Signed ACL Policy */}
          {tab === 'policy' && (
            <>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
                <span style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
                  Default-Deny rules signed by any Admin in the Trust Ring (<code>SignedPolicy</code>) and synced over APQT/1.
                </span>
                {isCa && (
                  <div style={{ display: 'flex', gap: 6 }}>
                    <button
                      type="button"
                      className="anix-btn"
                      style={{ fontSize: 12 }}
                      onClick={() => setRules(THREE_TIER_PRESET.map((r) => ({ ...r })))}
                    >
                      Load 3-Tier Preset
                    </button>
                    <button
                      type="button"
                      className="anix-btn"
                      style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 4 }}
                      onClick={() =>
                        setRules((prev) => [...prev, { src: '', dst: '', allow: '', deny: '' }])
                      }
                    >
                      <Plus size={12} />
                      Add Rule
                    </button>
                  </div>
                )}
              </div>

              {rules.length === 0 ? (
                <div
                  style={{
                    padding: '20px 12px',
                    textAlign: 'center',
                    fontSize: 12.5,
                    color: 'var(--anix-alias-label-tertiary)',
                    border: '1px dashed var(--anix-alias-border-l3)',
                    borderRadius: 10,
                  }}
                >
                  No custom ACL rules configured (built-in role baseline active).
                </div>
              ) : (
                rules.map((r, idx) => (
                  <div
                    key={idx}
                    style={{
                      padding: 10,
                      borderRadius: 10,
                      border: '1px solid var(--anix-alias-border-l3)',
                      background: 'var(--anix-alias-bg-layer-2)',
                      display: 'grid',
                      gridTemplateColumns: '1fr 1fr auto',
                      gap: 8,
                      alignItems: 'center',
                    }}
                  >
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 3, fontSize: 11 }}>
                      <span>src (role:/tag:/node:/*)</span>
                      <input
                        type="text"
                        className="anix-modal-input"
                        style={{ height: 30, fontSize: 12, fontFamily: 'var(--anix-font-family-code)' }}
                        disabled={!isCa}
                        placeholder="tag:dev"
                        value={r.src}
                        onChange={(e) =>
                          setRules((prev) =>
                            prev.map((x, i) => (i === idx ? { ...x, src: e.target.value } : x)),
                          )
                        }
                      />
                    </label>
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 3, fontSize: 11 }}>
                      <span>dst (empty = any target)</span>
                      <input
                        type="text"
                        className="anix-modal-input"
                        style={{ height: 30, fontSize: 12, fontFamily: 'var(--anix-font-family-code)' }}
                        disabled={!isCa}
                        placeholder="tag:dev, tag:builder"
                        value={r.dst}
                        onChange={(e) =>
                          setRules((prev) =>
                            prev.map((x, i) => (i === idx ? { ...x, dst: e.target.value } : x)),
                          )
                        }
                      />
                    </label>
                    {isCa ? (
                      <button
                        type="button"
                        className="anix-icon-btn"
                        style={{ alignSelf: 'end', marginBottom: 2 }}
                        onClick={() => setRules((prev) => prev.filter((_, i) => i !== idx))}
                        title="Remove rule"
                      >
                        <Trash2 size={13} />
                      </button>
                    ) : (
                      <div />
                    )}
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 3, fontSize: 11 }}>
                      <span>allow (cap:exec*, cap:notify*, workbench:*)</span>
                      <input
                        type="text"
                        className="anix-modal-input"
                        style={{ height: 30, fontSize: 12, fontFamily: 'var(--anix-font-family-code)' }}
                        disabled={!isCa}
                        placeholder="cap:*, workbench:read, workbench:write"
                        value={r.allow}
                        onChange={(e) =>
                          setRules((prev) =>
                            prev.map((x, i) => (i === idx ? { ...x, allow: e.target.value } : x)),
                          )
                        }
                      />
                    </label>
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 3, fontSize: 11 }}>
                      <span>deny (always overrides allow)</span>
                      <input
                        type="text"
                        className="anix-modal-input"
                        style={{ height: 30, fontSize: 12, fontFamily: 'var(--anix-font-family-code)' }}
                        disabled={!isCa}
                        placeholder="cap:spawn.*"
                        value={r.deny}
                        onChange={(e) =>
                          setRules((prev) =>
                            prev.map((x, i) => (i === idx ? { ...x, deny: e.target.value } : x)),
                          )
                        }
                      />
                    </label>
                  </div>
                ))
              )}

              {isCa && (
                <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                  <button
                    type="button"
                    className="anix-btn primary"
                    disabled={applyingPolicy}
                    onClick={() => void handleApplyPolicy()}
                    style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
                  >
                    {applyingPolicy ? <Loader2 size={13} className="spin" /> : <ShieldCheck size={13} />}
                    Sign &amp; Push Policy to Cluster
                  </button>
                </div>
              )}
            </>
          )}

          {/* TAB 3: Paired Browser Sessions */}
          {tab === 'sessions' && (
            <>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                <span style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
                  Active <code>HttpOnly; SameSite=Strict</code> browser sessions paired with this host.
                </span>
                {sessions.length > 0 && (
                  <button
                    type="button"
                    className="anix-btn"
                    style={{ fontSize: 12, color: 'var(--anix-alias-state-error-primary)' }}
                    disabled={revokingSess === 'all'}
                    onClick={() => void handleRevokeSession('all')}
                  >
                    Revoke All
                  </button>
                )}
              </div>

              {sessions.length === 0 ? (
                <div
                  style={{
                    padding: '20px 12px',
                    textAlign: 'center',
                    fontSize: 12.5,
                    color: 'var(--anix-alias-label-tertiary)',
                  }}
                >
                  No paired remote browser sessions (loopback localhost access requires no session).
                </div>
              ) : (
                sessions.map((s) => (
                  <div
                    key={s.session_id}
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 10,
                      padding: '8px 10px',
                      borderRadius: 8,
                      border: '1px solid var(--anix-alias-border-l3)',
                    }}
                  >
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 2 }}>
                      <span
                        style={{
                          fontWeight: 600,
                          fontSize: 13,
                          display: 'inline-flex',
                          alignItems: 'center',
                          flexWrap: 'wrap',
                          gap: 6,
                        }}
                      >
                        <span>{s.label}</span>
                        {s.principal?.kind === 'user' && (
                          <span
                            style={{
                              fontSize: 11,
                              fontWeight: 500,
                              padding: '1px 6px',
                              borderRadius: 999,
                              background: 'var(--anix-alias-accent-bg-subtle, var(--anix-alias-bg-layer-2))',
                              color: 'var(--anix-alias-accent-primary, var(--anix-alias-label-primary))',
                            }}
                            title={`${s.principal.issuer} · ${s.principal.subject}`}
                          >
                            {s.principal.display_name || s.principal.email || s.principal.subject}
                            {s.principal.roles && s.principal.roles.length > 0
                              ? ` (${s.principal.roles.join(',')})`
                              : ''}
                          </span>
                        )}
                        {s.provider && (
                          <span
                            style={{
                              fontSize: 10.5,
                              fontWeight: 500,
                              padding: '1px 6px',
                              borderRadius: 999,
                              border: '1px solid var(--anix-alias-border-l3)',
                              color: 'var(--anix-alias-label-tertiary)',
                            }}
                          >
                            {s.provider}
                          </span>
                        )}
                        {parseDeviceOs(s.user_agent) && (
                          <span
                            style={{
                              fontSize: 11,
                              fontWeight: 500,
                              padding: '1px 6px',
                              borderRadius: 999,
                              background: 'var(--anix-alias-bg-layer-2)',
                              color: 'var(--anix-alias-label-secondary)',
                            }}
                          >
                            {parseDeviceOs(s.user_agent)}
                          </span>
                        )}
                      </span>
                      <span
                        style={{
                          fontFamily: 'var(--anix-font-family-code)',
                          fontSize: 11,
                          color: 'var(--anix-alias-label-tertiary)',
                        }}
                        title={s.user_agent || undefined}
                      >
                        {s.session_id} · active {fmtDate(s.last_used_at || s.created_at)} · created{' '}
                        {fmtDate(s.created_at)} · expires {fmtDate(s.expires_at)}
                      </span>
                    </div>
                    <button
                      type="button"
                      className="anix-btn"
                      disabled={revokingSess === s.session_id}
                      onClick={() => void handleRevokeSession(s.session_id)}
                      style={{ fontSize: 12, color: 'var(--anix-alias-state-error-primary)' }}
                    >
                      {revokingSess === s.session_id ? 'Revoking…' : 'Revoke'}
                    </button>
                  </div>
                ))
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}
