import { useEffect, useMemo, useState } from 'react';
import { X } from 'lucide-react';
import { createBot } from '../api';
import { useI18n } from '../lib/i18n';
import type { GlobalMeshNode } from '../types';

interface CreateBotModalProps {
  open: boolean;
  defaultHostNodeId?: string | null;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  onClose: () => void;
  onCreated: (botId: string, hostNodeId: string | null) => Promise<void> | void;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

export function CreateBotModal({
  open,
  defaultHostNodeId = null,
  gateways,
  localGatewayId,
  onClose,
  onCreated,
  onToast,
}: CreateBotModalProps) {
  const { t } = useI18n();
  const [targetNodeId, setTargetNodeId] = useState<string | null>(defaultHostNodeId);
  const [newId, setNewId] = useState('');
  const [newName, setNewName] = useState('');
  const [newDesc, setNewDesc] = useState('');
  const [newInstr, setNewInstr] = useState('');
  const [newAcp, setNewAcp] = useState('');
  const [creating, setCreating] = useState(false);

  const onlineGateways = useMemo(
    () => gateways.filter((g) => g.online || g.id === localGatewayId),
    [gateways, localGatewayId],
  );

  useEffect(() => {
    if (!open) return;
    const normalized =
      defaultHostNodeId && defaultHostNodeId !== localGatewayId ? defaultHostNodeId : null;
    setTargetNodeId(normalized);
  }, [open, defaultHostNodeId, localGatewayId]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  if (!open) return null;

  const handleCreateBot = async () => {
    const cleanId = newId.trim().toLowerCase();
    if (!cleanId) {
      onToast(t('bots.err_id_required'), 'error');
      return;
    }
    const targetHost = targetNodeId && targetNodeId !== localGatewayId ? targetNodeId : null;
    setCreating(true);
    try {
      const created = await createBot(
        {
          id: cleanId,
          name: newName.trim() || cleanId,
          description: newDesc.trim(),
          instructions: newInstr.trim(),
          export: 'private',
          binding: {
            acp_profile: newAcp.trim() || undefined,
            policy: 'auto',
            idle_sleep_secs: 300,
            muted_in_sidebar: true,
          },
        },
        targetHost,
      );
      setNewId('');
      setNewName('');
      setNewDesc('');
      setNewInstr('');
      setNewAcp('');
      onClose();
      onToast(t('bots.toast_created', { id: created.bot.id }), 'success');
      await onCreated(created.bot.id, targetHost);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setCreating(false);
    }
  };

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      data-testid="create-bot-modal"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="anix-modal" style={{ maxWidth: 500, width: '92vw' }}>
        <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
          <span style={{ fontWeight: 600, fontSize: 14.5 }}>{t('bots.create_title')}</span>
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onClose}
            aria-label={t('common.close')}
          >
            <X size={15} />
          </button>
        </div>
        <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          {onlineGateways.length > 1 && (
            <label className="anix-bots-field">
              <span className="anix-bots-field-label">{t('bots.field_host_node')}</span>
              <select
                className="anix-input"
                value={targetNodeId ?? localGatewayId ?? ''}
                onChange={(e) => {
                  const val = e.target.value;
                  setTargetNodeId(val === localGatewayId || !val ? null : val);
                }}
              >
                {onlineGateways.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.id === localGatewayId ? `${g.id} (${t('common.this_computer')})` : g.id}
                  </option>
                ))}
              </select>
            </label>
          )}
          <div className="anix-bots-grid-2">
            <label className="anix-bots-field">
              <span className="anix-bots-field-label">{t('bots.field_id')}</span>
              <input
                className="anix-input"
                placeholder="ops-watchdog"
                value={newId}
                onChange={(e) => setNewId(e.target.value)}
              />
            </label>
            <label className="anix-bots-field">
              <span className="anix-bots-field-label">{t('bots.field_name')}</span>
              <input
                className="anix-input"
                placeholder="Ops Watchdog"
                value={newName}
                onChange={(e) => setNewName(e.target.value)}
              />
            </label>
          </div>
          <label className="anix-bots-field">
            <span className="anix-bots-field-label">{t('bots.field_desc')}</span>
            <input
              className="anix-input"
              value={newDesc}
              onChange={(e) => setNewDesc(e.target.value)}
            />
          </label>
          <label className="anix-bots-field">
            <span className="anix-bots-field-label">{t('bots.field_acp')}</span>
            <input
              className="anix-input"
              placeholder={t('bots.field_acp_ph')}
              value={newAcp}
              onChange={(e) => setNewAcp(e.target.value)}
            />
          </label>
          <label className="anix-bots-field">
            <span className="anix-bots-field-label">{t('bots.field_instructions')}</span>
            <textarea
              className="anix-input mono"
              rows={4}
              value={newInstr}
              onChange={(e) => setNewInstr(e.target.value)}
            />
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="anix-btn" onClick={onClose}>
              {t('common.cancel')}
            </button>
            <button
              type="button"
              className="anix-btn primary"
              disabled={creating}
              onClick={() => void handleCreateBot()}
            >
              {t('bots.create_btn')}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
