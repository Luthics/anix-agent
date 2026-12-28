import {
  Activity,
  AlertTriangle,
  AudioLines,
  Bell,
  Bookmark,
  Bot,
  Building2,
  Calendar,
  Check,
  CheckCircle2,
  CheckSquare,
  Clock,
  Code2,
  Cpu,
  Database,
  ExternalLink,
  FileText,
  Folder,
  FolderOpen,
  GitBranch,
  Globe,
  HardDrive,
  Image,
  Layers,
  Link2,
  MessageSquare,
  Mic,
  Paperclip,
  Plus,
  Puzzle,
  Radio,
  Search,
  Send,
  Settings,
  Shield,
  ShieldAlert,
  SlidersHorizontal,
  Sparkles,
  Tag,
  Terminal,
  Upload,
  Volume2,
  Wand2,
  Zap,
} from 'lucide-react';

/**
 * Strict Lucide icon allowlist mapper for declarative plugin UI slots (`composer_actions` & `status_bar`).
 * Never renders arbitrary raw SVG or HTML strings.
 */
export function renderSlotIcon(
  name: string | null | undefined,
  size = 14,
  fallback: 'puzzle' | 'radio' = 'puzzle',
) {
  const key = (name ?? '').trim().toLowerCase();
  switch (key) {
    case 'mic':
    case 'microphone':
    case 'voice':
      return <Mic size={size} />;
    case 'audio':
    case 'audio-lines':
    case 'waveform':
      return <AudioLines size={size} />;
    case 'volume':
    case 'volume-2':
      return <Volume2 size={size} />;
    case 'sparkles':
    case 'ai':
      return <Sparkles size={size} />;
    case 'wand':
    case 'wand-2':
      return <Wand2 size={size} />;
    case 'paperclip':
    case 'attach':
      return <Paperclip size={size} />;
    case 'file':
    case 'file-text':
    case 'doc':
      return <FileText size={size} />;
    case 'folder':
      return <Folder size={size} />;
    case 'folder-open':
      return <FolderOpen size={size} />;
    case 'upload':
      return <Upload size={size} />;
    case 'image':
      return <Image size={size} />;
    case 'check':
      return <Check size={size} />;
    case 'ok':
    case 'check-circle':
    case 'check-circle-2':
      return <CheckCircle2 size={size} />;
    case 'check-square':
    case 'checklist':
      return <CheckSquare size={size} />;
    case 'warn':
    case 'warning':
    case 'alert-triangle':
      return <AlertTriangle size={size} />;
    case 'shield':
      return <Shield size={size} />;
    case 'shield-alert':
      return <ShieldAlert size={size} />;
    case 'radio':
      return <Radio size={size} />;
    case 'activity':
      return <Activity size={size} />;
    case 'cpu':
      return <Cpu size={size} />;
    case 'database':
      return <Database size={size} />;
    case 'storage':
    case 'drive':
    case 'hard-drive':
      return <HardDrive size={size} />;
    case 'globe':
      return <Globe size={size} />;
    case 'link':
    case 'link-2':
      return <Link2 size={size} />;
    case 'git-branch':
    case 'branch':
      return <GitBranch size={size} />;
    case 'layers':
      return <Layers size={size} />;
    case 'terminal':
      return <Terminal size={size} />;
    case 'code':
    case 'code-2':
      return <Code2 size={size} />;
    case 'search':
      return <Search size={size} />;
    case 'send':
      return <Send size={size} />;
    case 'message':
    case 'message-square':
      return <MessageSquare size={size} />;
    case 'bot':
      return <Bot size={size} />;
    case 'bell':
      return <Bell size={size} />;
    case 'calendar':
      return <Calendar size={size} />;
    case 'clock':
      return <Clock size={size} />;
    case 'bookmark':
      return <Bookmark size={size} />;
    case 'tag':
      return <Tag size={size} />;
    case 'zap':
    case 'bolt':
      return <Zap size={size} />;
    case 'sliders':
      return <SlidersHorizontal size={size} />;
    case 'settings':
      return <Settings size={size} />;
    case 'external-link':
      return <ExternalLink size={size} />;
    case 'plus':
      return <Plus size={size} />;
    case 'building':
    case 'building-2':
      return <Building2 size={size} />;
    case 'puzzle':
      return <Puzzle size={size} />;
    default:
      return fallback === 'radio' ? <Radio size={size} /> : <Puzzle size={size} />;
  }
}
