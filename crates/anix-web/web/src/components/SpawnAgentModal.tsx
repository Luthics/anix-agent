import { useEffect, useState } from 'react';
import { X } from 'lucide-react';
import { sendHiveMessage } from '../api';
import { KNOWN_ACP_PROFILE_IDS } from '../lib/acpProfiles';
import { splitDelimitedList } from '../lib/format';

interface SpawnAgentModalProps {
  open: boolean;
  spawnerHosts: Array<{ host: string; cap: string; online: boolean }>;
  onClose: () => void;
  onSpawned: (agentId: string) => void;
}

const ACP_PROFILES: readonly string[] = KNOWN_ACP_PROFILE_IDS;
const ANIX_PRESETS = ['bash', 'review'];

export function SpawnAgentModal({
  open,
  spawnerHosts,
  onClose,
  onSpawned,
}: SpawnAgentModalProps) {
  const [host, setHost] = useState('');
  const [agentId, setAgentId] = useState('');
  const [backend, setBackend] = useState<'anix' | 'acp' | 'echo'>('anix');
  const [script, setScript] = useState('bash');
  const [caps, setCaps] = useState('');
  const [model, setModel] = useState('');
  const [cwd, setCwd] = useState('');
  const [resumeSession, setResumeSession] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    setError(null);
    if (!host && spawnerHosts.length > 0) {
      setHost(spawnerHosts[0].host);
    }
  }, [open, host, spawnerHosts]);

  useEffect(() => {
    if (backend === 'acp' && ANIX_PRESETS.includes(script)) {
      setScript('claude');
    } else if (backend === 'anix' && ACP_PROFILES.includes(script)) {
      setScript('bash');
    }
  }, [backend, script]);

  if (!open) return null;

  const handleSubmit = async () => {
    const cleanId = agentId.trim();
    if (!host) {
      setError('Select a target host advertising cap://spawn.*');
      return;
    }
    if (!cleanId) {
      setError('Agent ID is required');
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      const capList = splitDelimitedList(caps);
      const payload: Record<string, unknown> = {
        op: 'spawn',
        id: cleanId,
        backend,
        capabilities: capList,
      };
      if (backend === 'anix') {
        payload.agent = script.trim() || 'bash';
      } else if (backend === 'acp') {
        payload.profile = script.trim() || 'claude';
        if (resumeSession.trim()) payload.resume_session = resumeSession.trim();
      }
      if (model.trim()) payload.model = model.trim();
      if (cwd.trim()) payload.cwd = cwd.trim();

      const res = await sendHiveMessage(
        `cap://spawn.${host}`,
        JSON.stringify(payload),
        true,
        25,
      );
      if (!res.ok) {
        setError(res.error || res.reply || `Spawner exited with ${res.exit_code ?? 1}`);
        return;
      }
      onSpawned(cleanId);
      setAgentId('');
      setCaps('');
      setResumeSession('');
      onClose();
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="anix-modal-backdrop" onClick={() => !submitting && onClose()}>
      <div className="anix-modal" onClick={(e) => e.stopPropagation()} style={{ maxWidth: 480 }}>
        <div className="anix-modal-header">
          <h2 className="anix-modal-title">Spawn Resident Agent</h2>
          <button type="button" className="anix-icon-btn" onClick={onClose} disabled={submitting}>
            <X size={16} />
          </button>
        </div>

        <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          {error && (
            <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-state-error-primary)' }}>
              {error}
            </div>
          )}

          <div>
            <label className="anix-field-label">Target Host</label>
            <select
              className="anix-modal-input"
              value={host}
              onChange={(e) => setHost(e.target.value)}
            >
              {spawnerHosts.map((h) => (
                <option key={h.host} value={h.host}>
                  {h.host} ({h.cap})
                </option>
              ))}
            </select>
          </div>

          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
            <div>
              <label className="anix-field-label">Agent ID</label>
              <input
                type="text"
                className="anix-modal-input"
                placeholder="e.g. mac-reviewer"
                value={agentId}
                onChange={(e) => setAgentId(e.target.value)}
              />
            </div>

            <div>
              <label className="anix-field-label">Backend</label>
              <select
                className="anix-modal-input"
                value={backend}
                onChange={(e) => setBackend(e.target.value as 'anix' | 'acp' | 'echo')}
              >
                <option value="anix">anix (Native *.agent)</option>
                <option value="acp">acp (claude / codex / agy / dsh)</option>
                <option value="echo">echo (Lightweight test peer)</option>
              </select>
            </div>
          </div>

          {backend !== 'echo' && (
            <div>
              <label className="anix-field-label">
                {backend === 'acp' ? 'ACP Profile' : 'Agent Script'}
              </label>
              <input
                type="text"
                className="anix-modal-input"
                list="anix-spawn-presets"
                value={script}
                placeholder={backend === 'acp' ? 'claude / codex / agy / gemini / dsh' : 'bash / review'}
                onChange={(e) => setScript(e.target.value)}
              />
              <datalist id="anix-spawn-presets">
                {(backend === 'acp' ? ACP_PROFILES : ANIX_PRESETS).map((p) => (
                  <option key={p} value={p} />
                ))}
              </datalist>
            </div>
          )}

          <div>
            <label className="anix-field-label">Capabilities (comma-separated)</label>
            <input
              type="text"
              className="anix-modal-input"
              placeholder="code.review, rust.audit"
              value={caps}
              onChange={(e) => setCaps(e.target.value)}
            />
          </div>

          <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
            <div>
              <label className="anix-field-label">Model (optional)</label>
              <input
                type="text"
                className="anix-modal-input"
                placeholder="provider/model"
                value={model}
                onChange={(e) => setModel(e.target.value)}
              />
            </div>
            <div>
              <label className="anix-field-label">Work Dir (optional)</label>
              <input
                type="text"
                className="anix-modal-input"
                placeholder="/path/to/repo"
                value={cwd}
                onChange={(e) => setCwd(e.target.value)}
              />
            </div>
          </div>

          {backend === 'acp' && (
            <div>
              <label className="anix-field-label">Resume Session ID (optional)</label>
              <input
                type="text"
                className="anix-modal-input"
                placeholder="ACP session_id for session/load"
                value={resumeSession}
                onChange={(e) => setResumeSession(e.target.value)}
              />
            </div>
          )}
        </div>

        <div className="anix-modal-footer">
          <button type="button" className="anix-btn-ghost" onClick={onClose} disabled={submitting}>
            Cancel
          </button>
          <button
            type="button"
            className="anix-btn-primary"
            disabled={submitting || !agentId.trim()}
            onClick={() => void handleSubmit()}
          >
            {submitting ? 'Spawning…' : 'Spawn Agent'}
          </button>
        </div>
      </div>
    </div>
  );
}
