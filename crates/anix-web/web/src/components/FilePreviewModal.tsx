import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowUp,
  Check,
  Copy,
  Download,
  FileCode2,
  FileText,
  Folder,
  Loader2,
  X,
} from 'lucide-react';
import {
  buildNodeFileTransferUrl,
  fetchNodeFilePreview,
  type NodeFilePreviewDto,
} from '../api';
import { copyTextToClipboard } from '../lib/clipboard';
import { highlightCodeHtml } from '../lib/markdown';

export interface FilePreviewTarget {
  path: string;
  lineStart?: number;
  lineEnd?: number;
}

interface FilePreviewModalProps {
  target: FilePreviewTarget | null;
  nodeId: string | null;
  sessionId?: string | null;
  onClose: () => void;
  onNavigate: (next: FilePreviewTarget) => void;
}

function fmtSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export function FilePreviewModal({
  target,
  nodeId,
  sessionId,
  onClose,
  onNavigate,
}: FilePreviewModalProps) {
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [data, setData] = useState<NodeFilePreviewDto | null>(null);
  const [copiedPath, setCopiedPath] = useState(false);
  const [copiedCode, setCopiedCode] = useState(false);
  const [imgError, setImgError] = useState(false);
  const targetRowRef = useRef<HTMLTableRowElement | null>(null);

  useEffect(() => {
    if (!target) {
      setData(null);
      setError(null);
      setImgError(false);
      return;
    }
    let cancelled = false;
    setLoading(true);
    setError(null);
    setData(null);
    setImgError(false);
    void fetchNodeFilePreview(target.path, nodeId, sessionId)
      .then((res) => {
        if (!cancelled) {
          setData(res);
          setLoading(false);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : String(err));
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [target?.path, nodeId, sessionId]);

  // Close on Escape
  useEffect(() => {
    if (!target) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [target, onClose]);

  // Scroll highlighted line into center view once content renders
  useEffect(() => {
    if (!data || data.kind !== 'text' || !target?.lineStart) return;
    const id = window.requestAnimationFrame(() => {
      targetRowRef.current?.scrollIntoView({ block: 'center', behavior: 'instant' });
    });
    return () => window.cancelAnimationFrame(id);
  }, [data, target?.lineStart]);

  const highlightedLines = useMemo(() => {
    if (!data || data.kind !== 'text') return [];
    const lines = data.content.split('\n');
    // Syntax highlight per line cleanly (fast and preserves 1:1 line numbering without spanning tags across <tr>).
    // For huge files (>2000 lines), keep highlighting for fast languages or plain escape beyond cap.
    const shouldHighlight = lines.length <= 2500 && data.lang !== 'text';
    return lines.map((line) => (shouldHighlight ? highlightCodeHtml(line, data.lang) : line));
  }, [data]);

  if (!target) return null;

  const startLine = target.lineStart;
  const endLine = target.lineEnd ?? target.lineStart;
  const isPlainTextLines = data?.kind === 'text' && (highlightedLines.length > 2500 || data.lang === 'text');
  const displayPath = data?.path ?? target.path;
  const downloadUrl = buildNodeFileTransferUrl(displayPath, 'download', nodeId, sessionId);
  const rawImageUrl = buildNodeFileTransferUrl(displayPath, 'raw', nodeId, sessionId);

  const handleCopyPath = () => {
    const suffix =
      startLine !== undefined
        ? endLine && endLine !== startLine
          ? `:${startLine}-${endLine}`
          : `:${startLine}`
        : '';
    void copyTextToClipboard(`${displayPath}${suffix}`).then((ok) => {
      if (!ok) return;
      setCopiedPath(true);
      window.setTimeout(() => setCopiedPath(false), 1400);
    });
  };

  const handleCopySnippet = () => {
    if (!data || data.kind !== 'text') return;
    let text = data.content;
    if (startLine !== undefined) {
      const lines = data.content.split('\n');
      const s = Math.max(0, startLine - 1);
      const e = Math.min(lines.length, (endLine ?? startLine));
      if (s < e) text = lines.slice(s, e).join('\n');
    }
    void copyTextToClipboard(text).then((ok) => {
      if (!ok) return;
      setCopiedCode(true);
      window.setTimeout(() => setCopiedCode(false), 1400);
    });
  };

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="File preview"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="anix-modal dsw-file-modal">
        <div className="anix-modal-header" style={{ gap: 10 }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0, flex: 1 }}>
            {data?.kind === 'dir' ? (
              <Folder size={15} style={{ flexShrink: 0 }} />
            ) : (
              <FileCode2 size={15} style={{ flexShrink: 0 }} />
            )}
            <span
              style={{
                fontFamily: 'var(--ds-font-family-code)',
                fontSize: 12.5,
                fontWeight: 600,
                overflow: 'hidden',
                textOverflow: 'ellipsis',
                whiteSpace: 'nowrap',
              }}
              title={displayPath}
            >
              {displayPath}
            </span>
            {startLine !== undefined && (
              <span className="dsw-file-link-line" style={{ flexShrink: 0 }}>
                {endLine && endLine !== startLine ? `L${startLine}-${endLine}` : `L${startLine}`}
              </span>
            )}
            {nodeId && (
              <span
                style={{
                  fontSize: 11,
                  padding: '1px 6px',
                  borderRadius: 6,
                  background: 'var(--dsw-alias-bg-secondary)',
                  color: 'var(--dsw-alias-label-secondary)',
                  flexShrink: 0,
                }}
              >
                {nodeId}
              </span>
            )}
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexShrink: 0 }}>
            <button
              type="button"
              className="anix-btn"
              onClick={handleCopyPath}
              title="Copy file path"
              style={{ padding: '4px 8px', fontSize: 12 }}
            >
              {copiedPath ? <Check size={13} /> : <Copy size={13} />}
              {copiedPath ? 'Copied' : 'Path'}
            </button>
            {data?.kind === 'text' && (
              <button
                type="button"
                className="anix-btn"
                onClick={handleCopySnippet}
                title={startLine ? 'Copy highlighted lines' : 'Copy file contents'}
                style={{ padding: '4px 8px', fontSize: 12 }}
              >
                {copiedCode ? <Check size={13} /> : <Copy size={13} />}
                {copiedCode ? 'Copied' : startLine ? 'Lines' : 'Copy'}
              </button>
            )}
            {data && data.kind !== 'dir' && (
              <a
                href={downloadUrl}
                download={data.name}
                className="anix-btn"
                style={{ padding: '4px 8px', fontSize: 12, textDecoration: 'none' }}
              >
                <Download size={13} />
                Download
              </a>
            )}
            <button
              type="button"
              className="anix-icon-btn"
              onClick={onClose}
              aria-label="Close preview"
            >
              <X size={16} />
            </button>
          </div>
        </div>

        <div
          className="anix-modal-body"
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: 10,
            minHeight: 220,
            overflow: 'hidden',
          }}
        >
          {loading && (
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'center',
                gap: 8,
                padding: 40,
                color: 'var(--dsw-alias-label-secondary)',
              }}
            >
              <Loader2 size={16} className="spin" />
              Loading file from {nodeId ?? 'local host'}…
            </div>
          )}

          {error && (
            <div
              style={{
                padding: 14,
                borderRadius: 8,
                background: 'var(--dsw-alias-bg-secondary)',
                color: 'var(--dsw-alias-state-error-primary)',
                fontSize: 13,
                fontFamily: 'var(--ds-font-family-code)',
                whiteSpace: 'pre-wrap',
                wordBreak: 'break-word',
              }}
            >
              {error}
            </div>
          )}

          {data && data.kind === 'text' && (
            <>
              <div
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  fontSize: 11.5,
                  color: 'var(--dsw-alias-label-tertiary)',
                }}
              >
                <span>
                  {data.lang} · {data.total_lines} lines · {fmtSize(data.size)}
                </span>
                {data.truncated && (
                  <span style={{ color: '#f59e0b' }}>
                    Preview truncated at 512 KB (use Download for full file)
                  </span>
                )}
              </div>
              <div className="dsw-file-code-scroll">
                <table className="dsw-file-code-table">
                  <tbody>
                    {highlightedLines.map((lineHtml, idx) => {
                      const lineNum = idx + 1;
                      const isTarget =
                        startLine !== undefined &&
                        lineNum >= startLine &&
                        lineNum <= (endLine ?? startLine);
                      return (
                        <tr
                          key={lineNum}
                          ref={lineNum === startLine ? targetRowRef : undefined}
                          className={`dsw-file-line${isTarget ? ' is-target' : ''}`}
                        >
                          <td className="dsw-file-line-num">{lineNum}</td>
                          {isPlainTextLines ? (
                            <td className="dsw-file-line-code">{lineHtml || ' '}</td>
                          ) : (
                            <td
                              className="dsw-file-line-code"
                              dangerouslySetInnerHTML={{ __html: lineHtml || ' ' }}
                            />
                          )}
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </>
          )}

          {data && data.kind === 'dir' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6, overflow: 'auto', flex: 1 }}>
              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', fontSize: 12, color: 'var(--dsw-alias-label-tertiary)' }}>
                <span>
                  {data.entries.length} item(s){data.truncated ? ' (showing first 500)' : ''}
                </span>
                {data.parent && (
                  <button
                    type="button"
                    className="anix-btn"
                    onClick={() => onNavigate({ path: data.parent! })}
                    style={{ padding: '3px 8px', fontSize: 11.5 }}
                  >
                    <ArrowUp size={12} />
                    Parent
                  </button>
                )}
              </div>
              <div style={{ display: 'flex', flexDirection: 'column', gap: 2 }}>
                {data.entries.map((entry) => (
                  <button
                    key={entry.path}
                    type="button"
                    className="anix-btn"
                    onClick={() => onNavigate({ path: entry.path })}
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      padding: '6px 10px',
                      textAlign: 'left',
                      fontFamily: 'var(--ds-font-family-code)',
                      fontSize: 12.5,
                    }}
                  >
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
                      {entry.is_dir ? <Folder size={14} /> : <FileText size={14} />}
                      <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                        {entry.name}
                        {entry.is_dir ? '/' : ''}
                      </span>
                    </span>
                    <span style={{ fontSize: 11, color: 'var(--dsw-alias-label-tertiary)', flexShrink: 0 }}>
                      {entry.is_dir ? 'dir' : fmtSize(entry.size)}
                    </span>
                  </button>
                ))}
              </div>
            </div>
          )}

          {data && data.kind === 'image' && (
            <div style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 10, overflow: 'auto' }}>
              {imgError ? (
                <div
                  style={{
                    display: 'flex',
                    flexDirection: 'column',
                    alignItems: 'center',
                    gap: 8,
                    padding: '28px 20px',
                    borderRadius: 10,
                    background: 'var(--dsw-alias-bg-secondary)',
                    color: 'var(--dsw-alias-label-secondary)',
                    fontSize: 13,
                  }}
                >
                  <div>Failed to load image preview ({data.name})</div>
                  <div style={{ display: 'flex', gap: 8, marginTop: 4 }}>
                    <button
                      type="button"
                      className="anix-btn"
                      onClick={() => setImgError(false)}
                    >
                      Retry
                    </button>
                    <a
                      href={downloadUrl}
                      download={data.name}
                      className="anix-btn primary"
                      style={{ textDecoration: 'none' }}
                    >
                      <Download size={13} />
                      Download
                    </a>
                  </div>
                </div>
              ) : (
                <a
                  href={rawImageUrl}
                  target="_blank"
                  rel="noreferrer"
                  title="Open full resolution in new tab"
                  style={{ display: 'inline-flex', maxWidth: '100%' }}
                >
                  <img
                    src={rawImageUrl}
                    alt={data.name}
                    onError={() => setImgError(true)}
                    style={{
                      maxWidth: '100%',
                      maxHeight: '68vh',
                      borderRadius: 8,
                      border: '1px solid var(--dsw-alias-border-primary)',
                      background: 'rgba(255, 255, 255, 0.025)',
                    }}
                  />
                </a>
              )}
              <span style={{ fontSize: 12, color: 'var(--dsw-alias-label-tertiary)' }}>
                {data.mime} · {fmtSize(data.size)}
              </span>
            </div>
          )}

          {data && data.kind === 'binary' && (
            <div
              style={{
                display: 'flex',
                flexDirection: 'column',
                alignItems: 'center',
                gap: 10,
                padding: 32,
                color: 'var(--dsw-alias-label-secondary)',
              }}
            >
              <FileText size={28} />
              <div style={{ fontWeight: 600 }}>{data.name}</div>
              <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                Binary file ({data.mime} · {fmtSize(data.size)}) — cannot preview as text
              </div>
              <a
                href={downloadUrl}
                download={data.name}
                className="anix-btn primary"
                style={{ marginTop: 4, textDecoration: 'none' }}
              >
                <Download size={14} />
                Download File
              </a>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
