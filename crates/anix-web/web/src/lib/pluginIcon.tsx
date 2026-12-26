import type { ReactNode } from 'react';
import {
  Activity,
  BarChart3,
  Bell,
  BookOpen,
  Bot,
  Calendar,
  ClipboardList,
  Code2,
  Cpu,
  Database,
  FileText,
  Folder,
  GitBranch,
  Globe,
  Layers,
  Mail,
  MessageSquare,
  Monitor,
  Puzzle,
  ShieldCheck,
  Sparkles,
  Terminal,
  Wrench,
  Zap,
} from 'lucide-react';

/**
 * Resolve a POSIX plugin manifest `icon` field into a Lucide icon or direct emoji glyph.
 * Falls back cleanly to `<Puzzle />` for unrecognized names.
 */
export function renderPluginIcon(icon: string | null | undefined, size: number): ReactNode {
  const raw = (icon || '').trim();
  if (!raw) return <Puzzle size={size} />;

  // Allow plugins to pass a direct emoji / short non-ASCII symbol (e.g. "📋", "🖥️").
  if (raw.length <= 6 && /[^\x20-\x7E]/.test(raw)) {
    return (
      <span
        aria-hidden="true"
        style={{
          fontSize: Math.max(12, size - 1),
          lineHeight: 1,
          display: 'inline-flex',
          alignItems: 'center',
          justifyContent: 'center',
          width: size,
          height: size,
        }}
      >
        {raw}
      </span>
    );
  }

  switch (raw.toLowerCase()) {
    case 'git-branch':
    case 'tree':
      return <GitBranch size={size} />;
    case 'book-open':
    case 'notes':
      return <BookOpen size={size} />;
    case 'layers':
      return <Layers size={size} />;
    case 'monitor':
    case 'desktop':
    case 'screen':
      return <Monitor size={size} />;
    case 'board':
    case 'clipboard':
    case 'clipboard-list':
    case 'kanban':
      return <ClipboardList size={size} />;
    case 'message-square':
    case 'messages':
    case 'chat':
      return <MessageSquare size={size} />;
    case 'terminal':
    case 'shell':
      return <Terminal size={size} />;
    case 'database':
    case 'db':
    case 'store':
      return <Database size={size} />;
    case 'globe':
    case 'web':
    case 'browser':
      return <Globe size={size} />;
    case 'cpu':
    case 'gpu':
    case 'hardware':
      return <Cpu size={size} />;
    case 'activity':
    case 'pulse':
    case 'metrics':
      return <Activity size={size} />;
    case 'code':
    case 'code-2':
      return <Code2 size={size} />;
    case 'file-text':
    case 'doc':
    case 'docs':
      return <FileText size={size} />;
    case 'folder':
    case 'files':
      return <Folder size={size} />;
    case 'wrench':
    case 'tool':
    case 'tools':
      return <Wrench size={size} />;
    case 'bot':
    case 'agent':
      return <Bot size={size} />;
    case 'sparkles':
    case 'ai':
      return <Sparkles size={size} />;
    case 'zap':
    case 'lightning':
      return <Zap size={size} />;
    case 'calendar':
    case 'schedule':
      return <Calendar size={size} />;
    case 'mail':
    case 'inbox':
      return <Mail size={size} />;
    case 'bell':
    case 'alerts':
      return <Bell size={size} />;
    case 'shield':
    case 'security':
      return <ShieldCheck size={size} />;
    case 'bar-chart':
    case 'chart':
    case 'analytics':
      return <BarChart3 size={size} />;
    default:
      return <Puzzle size={size} />;
  }
}
