import { useCallback, useEffect, useRef, useState } from 'react';
import { Check, Copy, Loader2, RefreshCw, ShieldCheck } from 'lucide-react';
import {
  fetchAuthStatus,
  pollDevicePairing,
  startDevicePairing,
  type PairingChallengeDto,
} from '../api';
import { copyTextToClipboard } from '../lib/clipboard';

const PAIRING_STORAGE_KEY = 'anix.pairing.challenge';

function readStoredChallenge(): PairingChallengeDto | null {
  try {
    const raw = window.sessionStorage.getItem(PAIRING_STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<PairingChallengeDto>;
    if (
      typeof parsed.challenge_id !== 'string' ||
      typeof parsed.code !== 'string' ||
      typeof parsed.expires_at !== 'number'
    ) {
      return null;
    }
    const nowSec = Math.floor(Date.now() / 1000);
    if (parsed.expires_at <= nowSec + 5) {
      window.sessionStorage.removeItem(PAIRING_STORAGE_KEY);
      return null;
    }
    return {
      challenge_id: parsed.challenge_id,
      code: parsed.code,
      expires_at: parsed.expires_at,
      status: 'pending',
    };
  } catch {
    return null;
  }
}

function saveStoredChallenge(ch: PairingChallengeDto | null): void {
  try {
    if (ch) {
      window.sessionStorage.setItem(PAIRING_STORAGE_KEY, JSON.stringify(ch));
    } else {
      window.sessionStorage.removeItem(PAIRING_STORAGE_KEY);
    }
  } catch {
    // Ignore restricted storage
  }
}

interface AuthTokenModalProps {
  open: boolean;
  onPaired: () => void;
}

export function AuthTokenModal({ open, onPaired }: AuthTokenModalProps) {
  const [challenge, setChallenge] = useState<PairingChallengeDto | null>(null);
  const [pairError, setPairError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  const onPairedRef = useRef(onPaired);
  onPairedRef.current = onPaired;

  const beginPairing = useCallback(async (forceNew = false) => {
    setPairError(null);
    if (forceNew) {
      saveStoredChallenge(null);
      setChallenge(null);
    }
    try {
      const st = await fetchAuthStatus();
      if (st.authenticated) {
        saveStoredChallenge(null);
        onPairedRef.current();
        return;
      }

      if (!forceNew) {
        const stored = readStoredChallenge();
        if (stored) {
          const res = await pollDevicePairing(stored.challenge_id);
          if (res.status === 'approved') {
            saveStoredChallenge(null);
            onPairedRef.current();
            return;
          }
          if (res.status === 'pending') {
            setChallenge(stored);
            return;
          }
          saveStoredChallenge(null);
        }
      }

      const ch = await startDevicePairing();
      saveStoredChallenge(ch);
      setChallenge(ch);
    } catch {
      setPairError('Could not start device pairing — check that the Anix host is reachable.');
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    void beginPairing(false);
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
        saveStoredChallenge(null);
        onPairedRef.current();
      } else if (res.status === 'expired' || res.status === 'denied') {
        window.clearInterval(timer);
        saveStoredChallenge(null);
        setChallenge((prev) => (prev ? { ...prev, status: res.status } : null));
      }
    }, 1800);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [open, challenge]);

  if (!open) return null;

  const approveCmd = challenge ? `anix-agent web approve ${challenge.code}` : '';

  const handleCopyCmd = () => {
    if (!approveCmd) return;
    void copyTextToClipboard(approveCmd).then((ok) => {
      if (!ok) return;
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    });
  };

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Pair browser with Anix host"
    >
      <div className="anix-modal" style={{ maxWidth: 440 }}>
        <div className="anix-modal-header">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <ShieldCheck size={16} />
            <span style={{ fontWeight: 600, fontSize: 14.5 }}>Pair This Browser</span>
          </div>
        </div>

        <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <p
            style={{
              margin: 0,
              fontSize: 13,
              color: 'var(--anix-alias-label-secondary)',
              lineHeight: 1.5,
            }}
          >
            Approve this browser in your host terminal to receive a revocable{' '}
            <code style={{ fontFamily: 'var(--anix-font-family-code)', fontSize: 12 }}>HttpOnly</code>{' '}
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
                  background: 'var(--anix-alias-bg-secondary)',
                  border: '1px solid var(--anix-alias-border-primary)',
                }}
              >
                <div
                  style={{
                    fontFamily: 'var(--anix-font-family-code)',
                    fontSize: 30,
                    fontWeight: 700,
                    letterSpacing: '0.16em',
                    color: 'var(--anix-alias-label-primary)',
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
                    color: 'var(--anix-alias-label-tertiary)',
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
                  background: 'var(--anix-alias-bg-secondary)',
                  border: '1px solid var(--anix-alias-border-primary)',
                }}
              >
                <code
                  style={{
                    fontFamily: 'var(--anix-font-family-code)',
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
                  className="anix-btn"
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
              <span style={{ fontSize: 12.5, color: 'var(--anix-alias-state-error-primary)' }}>
                Pairing code {challenge.status}. Request a new code.
              </span>
              <button
                type="button"
                className="anix-btn primary"
                onClick={() => void beginPairing(true)}
                style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}
              >
                <RefreshCw size={13} />
                New Code
              </button>
            </div>
          )}

          {pairError && (
            <div style={{ fontSize: 12.5, color: 'var(--anix-alias-state-error-primary)' }}>
              {pairError}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
