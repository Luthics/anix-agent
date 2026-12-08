import { useCallback, useEffect, useRef, useState } from 'react';
import { Check, Copy, KeyRound, Loader2, RefreshCw, ShieldCheck } from 'lucide-react';
import {
  fetchAuthStatus,
  pollDevicePairing,
  startDevicePairing,
  type PairingChallengeDto,
} from '../api';

interface AuthTokenModalProps {
  open: boolean;
  onPaired: () => void;
  onUnlock: (token: string) => Promise<boolean>;
}

export function AuthTokenModal({ open, onPaired, onUnlock }: AuthTokenModalProps) {
  const [challenge, setChallenge] = useState<PairingChallengeDto | null>(null);
  const [pairError, setPairError] = useState<string | null>(null);
  const [legacyEnabled, setLegacyEnabled] = useState(false);
  const [showLegacy, setShowLegacy] = useState(false);
  const [copied, setCopied] = useState(false);

  const [token, setToken] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [tokenError, setTokenError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const onPairedRef = useRef(onPaired);
  onPairedRef.current = onPaired;

  const beginPairing = useCallback(async () => {
    setPairError(null);
    setChallenge(null);
    try {
      const [st, ch] = await Promise.all([fetchAuthStatus(), startDevicePairing()]);
      setLegacyEnabled(st.legacy_token_enabled);
      if (st.authenticated) {
        onPairedRef.current();
        return;
      }
      setChallenge(ch);
    } catch {
      setPairError('Could not start device pairing — check that the Anix host is reachable.');
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    setTokenError(null);
    setSubmitting(false);
    setShowLegacy(false);
    void beginPairing();
  }, [open, beginPairing]);

  useEffect(() => {
    if (!open || !challenge || challenge.status !== 'pending') return;
    let cancelled = false;
    const timer = window.setInterval(async () => {
      if (cancelled) return;
      const res = await pollDevicePairing(challenge.challenge_id);
      if (cancelled) return;
      if (res.status === 'approved') {
        window.clearInterval(timer);
        onPairedRef.current();
      } else if (res.status === 'expired' || res.status === 'denied') {
        window.clearInterval(timer);
        setChallenge((prev) => (prev ? { ...prev, status: res.status } : null));
      }
    }, 1800);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [open, challenge]);

  useEffect(() => {
    if (showLegacy) {
      const t = window.setTimeout(() => inputRef.current?.focus(), 40);
      return () => window.clearTimeout(t);
    }
  }, [showLegacy]);

  if (!open) return null;

  const approveCmd = challenge ? `anix-agent web approve ${challenge.code}` : '';

  const handleCopyCmd = () => {
    if (!approveCmd) return;
    void navigator.clipboard?.writeText(approveCmd);
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1600);
  };

  const handleLegacySubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = token.trim();
    if (!trimmed || submitting) return;
    setSubmitting(true);
    setTokenError(null);
    const ok = await onUnlock(trimmed);
    setSubmitting(false);
    if (!ok) {
      setTokenError('Invalid token.');
    } else {
      setToken('');
    }
  };

  return (
    <div
      className="dsh-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Pair browser with Anix host"
    >
      <div className="dsh-modal" style={{ maxWidth: 440 }}>
        <div className="dsh-modal-header">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <ShieldCheck size={16} />
            <span style={{ fontWeight: 600, fontSize: 14.5 }}>Pair This Browser</span>
          </div>
        </div>

        <div className="dsh-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <p
            style={{
              margin: 0,
              fontSize: 13,
              color: 'var(--dsw-alias-label-secondary)',
              lineHeight: 1.5,
            }}
          >
            Approve this browser in your host terminal to receive a revocable{' '}
            <code style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12 }}>HttpOnly</code>{' '}
            session cookie (zero tokens in URLs).
          </p>

          {challenge && challenge.status === 'pending' && (
            <>
              <div
                style={{
                  display: 'flex',
                  flexDirection: 'column',
                  alignItems: 'center',
                  gap: 8,
                  padding: '16px 12px',
                  borderRadius: 10,
                  background: 'var(--dsw-alias-bg-secondary)',
                  border: '1px solid var(--dsw-alias-border-primary)',
                }}
              >
                <div
                  style={{
                    fontFamily: 'var(--ds-font-family-code)',
                    fontSize: 30,
                    fontWeight: 700,
                    letterSpacing: '0.16em',
                    color: 'var(--dsw-alias-label-primary)',
                  }}
                >
                  {challenge.code}
                </div>
                <div
                  style={{
                    display: 'inline-flex',
                    alignItems: 'center',
                    gap: 6,
                    fontSize: 12,
                    color: 'var(--dsw-alias-label-tertiary)',
                  }}
                >
                  <Loader2 size={12} className="spin" />
                  Waiting for terminal approval…
                </div>
              </div>

              <div
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: 8,
                  padding: '8px 10px',
                  borderRadius: 8,
                  background: 'var(--dsw-alias-bg-secondary)',
                  border: '1px solid var(--dsw-alias-border-primary)',
                }}
              >
                <code
                  style={{
                    fontFamily: 'var(--ds-font-family-code)',
                    fontSize: 12,
                    overflow: 'hidden',
                    textOverflow: 'ellipsis',
                    whiteSpace: 'nowrap',
                  }}
                >
                  {approveCmd}
                </code>
                <button
                  type="button"
                  className="dsh-btn"
                  onClick={handleCopyCmd}
                  style={{ padding: '4px 8px', fontSize: 12, flexShrink: 0 }}
                >
                  {copied ? <Check size={13} /> : <Copy size={13} />}
                  {copied ? 'Copied' : 'Copy'}
                </button>
              </div>
            </>
          )}

          {challenge && challenge.status !== 'pending' && (
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10 }}>
              <span style={{ fontSize: 12.5, color: 'var(--dsw-alias-state-error-primary)' }}>
                Pairing code {challenge.status}. Request a new code.
              </span>
              <button
                type="button"
                className="dsh-btn primary"
                onClick={() => void beginPairing()}
                style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}
              >
                <RefreshCw size={13} />
                New Code
              </button>
            </div>
          )}

          {pairError && (
            <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-state-error-primary)' }}>
              {pairError}
            </div>
          )}

          {legacyEnabled && (
            <div style={{ borderTop: '1px solid var(--dsw-alias-border-primary)', paddingTop: 10 }}>
              {!showLegacy ? (
                <button
                  type="button"
                  className="dsh-btn"
                  onClick={() => setShowLegacy(true)}
                  style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 6 }}
                >
                  <KeyRound size={12} />
                  Use legacy access token instead
                </button>
              ) : (
                <form onSubmit={handleLegacySubmit} style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                  <input
                    ref={inputRef}
                    type="password"
                    autoComplete="current-password"
                    className="dsh-modal-input"
                    style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 13 }}
                    value={token}
                    onChange={(e) => setToken(e.target.value)}
                    placeholder="Legacy token…"
                    disabled={submitting}
                  />
                  {tokenError && (
                    <div style={{ fontSize: 12, color: 'var(--dsw-alias-state-error-primary)' }}>
                      {tokenError}
                    </div>
                  )}
                  <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                    <button
                      type="submit"
                      className="dsh-btn primary"
                      disabled={submitting || !token.trim()}
                    >
                      {submitting ? 'Verifying…' : 'Unlock'}
                    </button>
                  </div>
                </form>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
