/**
 * Harksome multi-tenant, agency onboarding, team access, and billing console overlay.
 *
 * Exposed JS hooks for host-console integration (`window.cometTenants`):
 *
 *   window.cometTenants.mount(state, call, switchTo, hooks?)
 *     - Mounts or updates the workspace switcher triggers, contextual workspace strips,
 *       and modal console overlay from `S.tenant`. Backwards-compatible with 3 args.
 *     - `state`: Server console state `tenant` payload.
 *       Supported `state.billing` contract:
 *         - `mode`: `'unconfigured' | 'test' | 'live'` (`'live'` ONLY when backend reports it)
 *         - `customer`: boolean
 *         - `plan`, `status`, `trial_ends_at`, `subscription_status`,
 *           `cancel_at_period_end`, `current_period_end`
 *         - Optional configured display values (never invented by UI):
 *           `plans`: `{ starter?: PlanMeta, agency?: PlanMeta }` where `PlanMeta` may include
 *             `{ price_label?, price?, interval?, workspaces?, seats?, contacts?, cta? }`
 *           `prices`: `{ starter?: string, agency?: string }`
 *           `contact_url`?: string (`https://`, `mailto:`, or safe `/` path)
 *           `contact_email`?: string
 *           `contact_label`?: string
 *     - `call(action, payload)`: Existing `/api/tenants` action dispatcher.
 *     - `switchTo(workspaceId)`: Workspace switcher callback.
 *     - `hooks` (optional object; can also be supplied via `configure(hooks)`):
 *       - `refresh?: () => Promise<void> | void` — refresh host console snapshot.
 *       - `navigate?: (screen, opts?) => void` — jump to Inbox/People/Campaigns/Pipeline/Activity/Settings.
 *       - `openMandates?: (agentId?) => void` — open `window.CometMandates` directly.
 *       - `runCommand?: (name, args) => Promise<any>` — optional host CRM command bridge
 *           used only for explicit user-triggered safe sample contact creation (`contact_create`).
 *       - `agents?: Array<{ id, name, enabled, can_write?, send_mode?, autonomy_mode? }>` —
 *           host workspace agents for accurate MCP setup completion status.
 *       - `simulation?: { mode?, external_delivery?, live_senders? }` — host simulation status.
 *       - `mcpUrl?: string` — override displayed `/mcp` endpoint URL.
 *       - `billing?: { plans?, prices?, contactUrl?, contactEmail?, contactLabel? }` —
 *           optional host-configured pricing/contact display metadata (never overrides `mode`).
 *       - `onBillingReturn?: (info) => void` — notified when `?billing=...` return param is handled.
 *       - `onEvent?: (event) => void` — optional lifecycle/UX event observer.
 *
 *   window.cometTenants.configure(hooks)
 *     - Merge persistent host integration hooks (survives `reset()` across sign-out/sign-in).
 *   window.cometTenants.open(tab?, trigger?)
 *     - Open overlay programmatically on `'overview' | 'setup' | 'inbox' | 'access' | 'billing' | 'platform'`.
 *   window.cometTenants.close()
 *     - Close overlay and wipe one-time secrets from memory.
 *   window.cometTenants.isOpen() -> boolean
 *   window.cometTenants.getActiveTab() -> string
 *   window.cometTenants.getOnboardingState() -> { kind, steps, completedCount, totalCount, dismissed }
 *   window.cometTenants.handleBillingReturn(kind)
 *     - Trigger checkout/portal return guidance programmatically (`'checkout_return'`,
 *       `'checkout_cancel'`, `'portal_return'`, `'checkout_error'`, `'portal_error'`).
 *       Never grants or mutates subscription access client-side.
 *   window.cometTenants.reset()
 *     - Wipe all volatile session/workspace state and remove injected DOM elements.
 */
(() => {
  'use strict';

  const DEFAULT_BRAND = '#b63310';
  const BRAND_SWATCHES = [
    ['#b63310', 'Harksome Ember'],
    ['#171719', 'Harksome Ink'],
    ['#1d5e7a', 'Deep Slate'],
    ['#3651b3', 'Cobalt'],
    ['#6344a6', 'Indigo'],
    ['#8f3f58', 'Berry'],
    ['#2f5d46', 'Pine'],
    ['#5e5c59', 'Graphite']
  ];
  const INVITE_ROLES = ['admin', 'operator', 'approver', 'viewer'];
  const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
  const TERMINAL_SUB_STATUSES = new Set(['canceled', 'incomplete_expired']);
  const INACTIVE_ORG_STATUSES = new Set(['canceled', 'unpaid', 'paused', 'incomplete_expired']);
  const TRIAL_SOON_DAYS = 3;

  const ROLE_INFO = {
    admin: {
      label: 'Admin',
      summary: 'Manage non-admin members, branding, agent tokens, sender domain, and CRM workflows. Eligible to receive a workspace ownership handoff.',
      ownerOnly: true
    },
    operator: {
      label: 'Operator',
      summary: 'Create and edit contacts, notes, pipeline records, audiences, and draft campaigns or paused plans. Cannot approve outreach or manage team.'
    },
    approver: {
      label: 'Approver',
      summary: 'Approve, decline, or request revisions on pending messages, outreach plans, and newsletter editions. Cannot invite members or manage billing.'
    },
    viewer: {
      label: 'Viewer',
      summary: 'Read-only access to workspace contacts, campaigns, pipeline, and activity.'
    }
  };

  // Strictly fictional sample contacts for safe onboarding rehearsal (never real people or domains).
  const FICTIONAL_SAMPLE_CONTACTS = [
    {
      name: 'Priya Shah',
      company: 'Juniper Works',
      email: 'priya@juniper.invalid',
      notes: 'Fictional sample contact. Requested a one-page onboarding overview by email.'
    },
    {
      name: 'Sam Rivera',
      company: 'Northline IT',
      email: 'sam@northline.invalid',
      notes: 'Fictional sample contact. Interested in reviewing response workflow and scheduling a short call.'
    },
    {
      name: 'Jamie Chen',
      company: 'Atlas Grove',
      email: 'jamie@atlas.invalid',
      notes: 'Fictional sample contact. Evaluating team onboarding; no external outreach authorized.'
    }
  ];

  // Server-enforced plan limits from src/tenants.rs (never invented prices).
  const KNOWN_PLAN_LIMITS = {
    trial: { workspaces: 3, seats: 10, contacts: 1000 },
    starter: { workspaces: 1, seats: 5, contacts: 10000 },
    agency: { workspaces: 50, seats: 250, contacts: 250000 }
  };

  const CT_ICONS = {
    chevrons: 'M7 15l5 5 5-5M7 9l5-5 5 5',
    close: 'M6 6l12 12M6 18L18 6',
    search: 'M17 10a7 7 0 1 0-14 0 7 7 0 1 0 14 0M15 15l6 6',
    refresh: 'M20 5v6h-6M4 19v-6h6M4 9a8.5 8.5 0 0 1 16 1M20 15a8.5 8.5 0 0 1-16-1',
    plus: 'M12 5v14M5 12h14',
    check: 'M5 12l4.5 4.5L20 6',
    right: 'M9 5l7 7-7 7',
    inbox: 'M3 13l3-9h12l3 9v6a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1zM3 13h5l1.8 3h4.4l1.8-3h5',
    building: 'M4 21V3h11v18M15 10h5v11M2 21h20M8 7h3M8 11h3M8 15h3',
    users: 'M3 20v-2a5 5 0 0 1 5-5h2a5 5 0 0 1 5 5v2M12.5 7a3.5 3.5 0 1 1-7 0 3.5 3.5 0 1 1 7 0M16 4a3.5 3.5 0 0 1 0 6.5M18 14a5 5 0 0 1 3 5v1',
    card: 'M3 7a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2zM3 10h18M7 15h4',
    shield: 'M12 2l8 3v6c0 5-4 9-8 11-4-2-8-6-8-11V5z',
    key: 'M15 7a4 4 0 1 0-3.87 5L4 19v2h3v-2h2v-2h2l1.13-1.13A4 4 0 0 0 15 7z',
    swap: 'M16 3l4 4-4 4M20 7H4M8 21l-4-4 4-4M4 17h16',
    copy: 'M9 9h10v11H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1',
    external: 'M14 5h5v5M10 14L19 5M19 14v5H5V5h5',
    alert: 'M12 9v4m0 4h.01M10.3 3.9L1.8 18.2A2 2 0 0 0 3.5 21h17a2 2 0 0 0 1.7-2.8L13.7 3.9a2 2 0 0 0-3.4 0z',
    compass: 'M12 2a10 10 0 1 0 0 20 10 10 0 1 0 0-20zm3.8 6.2-2.1 5.5-5.5 2.1 2.1-5.5z',
    flask: 'M9 3h6M10 3v5.2L5.2 17a2.5 2.5 0 0 0 2.2 3.7h9.2a2.5 2.5 0 0 0 2.2-3.7L14 8.2V3M7.5 14h9',
    terminal: 'M4 17l6-5-6-5M12 19h8',
    info: 'M12 16v-4m0-4h.01M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0'
  };

  const esc = v => String(v ?? '').replace(/[&<>"']/g, c => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
  }[c]));

  const icon = k => '<svg class="ct-icon" aria-hidden="true" viewBox="0 0 24 24"><path d="' + (CT_ICONS[k] || CT_ICONS.building) + '"/></svg>';
  const normRole = r => String(r || '').trim().toLowerCase();
  const isOrgOwner = st => Boolean(st?.organization?.owner) || normRole(st?.role) === 'owner';
  const isWorkspaceAdmin = st => {
    const r = normRole(st?.role);
    return r === 'owner' || r === 'admin' || Boolean(st?.organization?.owner);
  };
  const isPlatformAdmin = st => Boolean(st?.platform_admin);

  function safeHex(raw) {
    const s = String(raw || '').trim();
    const m = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(s);
    if (!m) return '';
    const hex = m[1].toLowerCase();
    if (hex.length === 3) {
      return '#' + hex[0] + hex[0] + hex[1] + hex[1] + hex[2] + hex[2];
    }
    return '#' + hex;
  }

  const INK_LUM = (() => {
    const lin = v => (v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4));
    return 0.2126 * lin(0x17 / 255) + 0.7152 * lin(0x17 / 255) + 0.0722 * lin(0x19 / 255);
  })();

  function contrastInk(hex) {
    const c = safeHex(hex) || DEFAULT_BRAND;
    const r = parseInt(c.slice(1, 3), 16) / 255;
    const g = parseInt(c.slice(3, 5), 16) / 255;
    const b = parseInt(c.slice(5, 7), 16) / 255;
    const lin = v => (v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4));
    const lum = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
    const inkRatio = (Math.max(lum, INK_LUM) + 0.05) / (Math.min(lum, INK_LUM) + 0.05);
    const whiteRatio = 1.05 / (lum + 0.05);
    return inkRatio >= whiteRatio ? '#171719' : '#ffffff';
  }

  function safeLogoUrl(raw) {
    const s = String(raw || '').trim();
    if (!s) return '';
    if (s.startsWith('/') && !s.startsWith('//')) return s;
    if (/^data:image\/(png|jpeg|jpg|webp|gif);base64,[a-z0-9+/=]+$/i.test(s)) return s;
    try {
      const u = new URL(s);
      if (u.username || u.password) return '';
      if ((u.protocol === 'https:' || u.protocol === 'http:') && typeof location !== 'undefined' && u.origin === location.origin) {
        return u.toString();
      }
    } catch {}
    return '';
  }

  function safeExternalUrl(raw) {
    const s = String(raw || '').trim();
    if (!s) return '';
    try {
      const u = new URL(s);
      if (u.username || u.password) return '';
      if (u.protocol === 'https:') return u.toString();
      if (u.protocol === 'http:' && (u.hostname === 'localhost' || u.hostname === '127.0.0.1')) {
        return u.toString();
      }
    } catch {}
    return '';
  }

  function safeContactHref(urlRaw, emailRaw) {
    const uStr = String(urlRaw || '').trim();
    if (uStr) {
      if (uStr.startsWith('/') && !uStr.startsWith('//')) return uStr;
      if (/^mailto:/i.test(uStr)) {
        const addr = uStr.slice(7).split('?')[0].trim();
        if (EMAIL_RE.test(addr)) return 'mailto:' + addr;
        return '';
      }
      const ext = safeExternalUrl(uStr);
      if (ext) return ext;
    }
    const email = String(emailRaw || '').trim();
    if (EMAIL_RE.test(email)) return 'mailto:' + email;
    return '';
  }

  function safeOriginUrl() {
    if (typeof location === 'undefined') return 'https://your-harksome-host';
    if (location.origin && /^https?:\/\//i.test(location.origin)) return location.origin;
    return 'https://your-harksome-host';
  }

  function resolveMcpUrl() {
    const custom = safeExternalUrl(hostHooks.mcpUrl);
    if (custom) return custom;
    return safeOriginUrl().replace(/\/+$/, '') + '/mcp';
  }

  function initials(name) {
    const parts = String(name || 'W').trim().split(/\s+/).filter(Boolean);
    if (!parts.length) return 'W';
    if (parts.length === 1) return parts[0].slice(0, 2).toUpperCase();
    return (parts[0][0] + parts[1][0]).toUpperCase();
  }

  function humanize(val) {
    if (val === 'starter') return 'One Company';
    const s = String(val || '').trim();
    if (!s) return '—';
    return s.replace(/[_-]+/g, ' ').replace(/\b\w/g, m => m.toUpperCase());
  }

  function fmtNum(v) {
    const n = Number(v);
    if (!Number.isFinite(n)) return '0';
    return Math.round(n).toLocaleString();
  }

  function fmtDate(val) {
    if (!val) return '';
    const d = new Date(val);
    if (!Number.isFinite(d.valueOf())) return '';
    return d.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' });
  }

  function fmtRelative(val) {
    if (!val) return '—';
    const d = new Date(val);
    if (!Number.isFinite(d.valueOf())) return String(val);
    const diffSec = Math.round((Date.now() - d.valueOf()) / 1000);
    if (Math.abs(diffSec) < 45) return 'Just now';
    if (diffSec > 0 && diffSec < 3600) return Math.round(diffSec / 60) + 'm ago';
    if (diffSec > 0 && diffSec < 86400) return Math.round(diffSec / 3600) + 'h ago';
    if (diffSec > 0 && diffSec < 86400 * 7) return Math.round(diffSec / 86400) + 'd ago';
    return d.toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
  }

  function trialInfo(val) {
    if (!val) return { text: '', days: null, expired: false, endingSoon: false, dateStr: '' };
    const d = new Date(val);
    if (!Number.isFinite(d.valueOf())) return { text: '', days: null, expired: false, endingSoon: false, dateStr: '' };
    const diffMs = d.valueOf() - Date.now();
    const days = Math.ceil(diffMs / 86400000);
    const dateStr = fmtDate(val);
    if (diffMs <= 0) {
      return { text: 'Trial ended ' + dateStr, days: 0, expired: true, endingSoon: false, dateStr };
    }
    if (days > 1) {
      return { text: 'Trial ends in ' + days + ' days (' + dateStr + ')', days, expired: false, endingSoon: days <= TRIAL_SOON_DAYS, dateStr };
    }
    if (days === 1) {
      return { text: 'Trial ends tomorrow (' + dateStr + ')', days: 1, expired: false, endingSoon: true, dateStr };
    }
    return { text: 'Trial ends today (' + dateStr + ')', days: 0, expired: false, endingSoon: true, dateStr };
  }

  function fmtTrial(val) {
    return trialInfo(val).text;
  }

  async function copyText(text) {
    const val = String(text ?? '');
    if (!val) return false;
    if (navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(val);
        return true;
      } catch {}
    }
    try {
      const ta = document.createElement('textarea');
      ta.value = val;
      ta.setAttribute('readonly', '');
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand('copy');
      ta.remove();
      return Boolean(ok);
    } catch {
      return false;
    }
  }

  // Persistent integrator hooks (survive reset() across sign-out/sign-in)
  let hostHooks = {};

  function emitEvent(name, detail) {
    if (typeof hostHooks.onEvent === 'function') {
      try {
        hostHooks.onEvent({ name, detail: detail || {} });
      } catch {}
    }
  }

  // Volatile in-memory session state (never persisted; wiped on reset/logout)
  let sessionEpoch = 0;
  let S = null;
  let callFn = null;
  let switchToFn = null;
  let isOpen = false;
  let activeTab = 'overview';
  let lastTrigger = null;
  let busyAction = '';
  let switchingId = '';
  let pendingRender = false;
  let banner = null;
  let showCreateWs = false;
  let createdWs = null;
  let revealedAgent = null;
  let billingLink = null;
  let billingError = null;
  let billingReturn = null;
  let checkedUrlBilling = false;
  let portalListenersBound = false;
  let docKeyListenerBound = false;

  // Onboarding / setup volatile state
  let setupDismissed = false;
  let setupSnippetMode = 'mcp'; // 'mcp' | 'oauth' | 'verify'
  let setupCreatedAgentCount = 0;
  let setupSampleResult = null;
  let showRoleCompare = false;
  let lastInvited = null;
  let lastTransferOffer = null;
  let confirmRevokeEmail = '';
  let confirmAcceptTransferId = '';
  let memberFilter = '';

  let overviewFilter = { q: '', kind: 'all', attention: 'all', sort: 'default' };
  let inbox = { loaded: false, loading: false, error: '', items: [], q: '', workspace: 'all', kind: 'all' };
  let pendingWorkspace = null;
  let transfers = { loaded: false, loading: false, error: '', items: [] };
  let platform = { loaded: false, loading: false, error: '', data: null, q: '', plan: 'all', status: 'all' };
  let drafts = {};

  function cloneState(raw) {
    return {
      ...raw,
      workspaces: Array.isArray(raw.workspaces)
        ? raw.workspaces.map(w => (w && typeof w === 'object' ? { ...w, brand: w.brand ? { ...w.brand } : {} } : w))
        : [],
      members: Array.isArray(raw.members)
        ? raw.members.map(m => (m && typeof m === 'object' ? { ...m } : m))
        : [],
      organization: raw.organization && typeof raw.organization === 'object' ? { ...raw.organization } : null,
      usage: raw.usage && typeof raw.usage === 'object' ? { ...raw.usage } : null,
      limits: raw.limits && typeof raw.limits === 'object' ? { ...raw.limits } : null,
      billing: raw.billing && typeof raw.billing === 'object'
        ? {
            ...raw.billing,
            plans: raw.billing.plans && typeof raw.billing.plans === 'object' ? { ...raw.billing.plans } : undefined,
            prices: raw.billing.prices && typeof raw.billing.prices === 'object' ? { ...raw.billing.prices } : undefined
          }
        : null
    };
  }

  function workspaces() {
    return Array.isArray(S?.workspaces) ? S.workspaces : [];
  }

  function currentWorkspace() {
    const list = workspaces();
    return list.find(w => w && w.id === S?.current) || list[0] || null;
  }

  function orgWorkspaces() {
    const orgId = S?.organization?.id;
    const list = workspaces();
    if (!orgId) return list;
    return list.filter(w => w && (!w.organization_id || w.organization_id === orgId));
  }

  function wsDisplayName(w) {
    const dn = String(w?.brand?.display_name || '').trim();
    return dn || String(w?.name || 'Workspace');
  }

  function wsBrandColor(w) {
    return safeHex(w?.brand?.color) || DEFAULT_BRAND;
  }

  function membersList() {
    return Array.isArray(S?.members) ? S.members : [];
  }

  function totalPending() {
    return workspaces().reduce((acc, w) => acc + Math.max(0, Number(w?.pending) || 0), 0);
  }

  // Strictly report 'live' ONLY when the backend explicitly reports billing.mode === 'live'.
  function resolvedBillingMode() {
    const raw = normRole(S?.billing?.mode);
    if (raw === 'live') return 'live';
    if (raw === 'test') return 'test';
    return 'unconfigured';
  }

  function isSubscriptionActive() {
    if (!S) return true;
    if (S.active === false) return false;
    const org = S.organization || {};
    const status = normRole(org.status || S.billing?.status || '');
    if (status && INACTIVE_ORG_STATUSES.has(status)) return false;
    if (status === 'trialing') {
      const ti = trialInfo(org.trial_ends_at || S.billing?.trial_ends_at);
      if (ti.expired) return false;
    }
    return true;
  }

  function hasLiveSubscription() {
    const subStatus = normRole(S?.billing?.subscription_status || '');
    return Boolean(subStatus && !TERMINAL_SUB_STATUSES.has(subStatus));
  }

  function resolveContactConfig() {
    const b = S?.billing || {};
    const hb = hostHooks.billing || {};
    const href = safeContactHref(b.contact_url || hb.contactUrl, b.contact_email || hb.contactEmail);
    const label = String(b.contact_label || hb.contactLabel || 'Contact us').trim() || 'Contact us';
    return { href, label };
  }

  function resolvePlanConfig(planKey) {
    const b = S?.billing || {};
    const hb = hostHooks.billing || {};
    const backendMeta = (b.plans && typeof b.plans[planKey] === 'object' && b.plans[planKey]) || {};
    const hostMeta = (hb.plans && typeof hb.plans[planKey] === 'object' && hb.plans[planKey]) || {};
    const defaults = KNOWN_PLAN_LIMITS[planKey] || { workspaces: 1, seats: 5, contacts: 1000 };

    const rawPrice =
      backendMeta.price_label ||
      backendMeta.price ||
      b.prices?.[planKey] ||
      hostMeta.price_label ||
      hostMeta.price ||
      hb.prices?.[planKey] ||
      ({ starter: '$99', agency: '$499' }[planKey] || '');
    const priceLabel = String(rawPrice || '').trim();
    const interval = String(backendMeta.interval || hostMeta.interval || (['$99','$499'].includes(priceLabel) ? 'month' : '')).trim();

    const numOr = (a, c, fallback) => {
      const n1 = Number(a);
      if (Number.isFinite(n1) && n1 > 0) return n1;
      const n2 = Number(c);
      if (Number.isFinite(n2) && n2 > 0) return n2;
      return fallback;
    };

    return {
      priceLabel,
      interval,
      workspaces: numOr(backendMeta.workspaces, hostMeta.workspaces, defaults.workspaces),
      seats: numOr(backendMeta.seats, hostMeta.seats, defaults.seats),
      contacts: numOr(backendMeta.contacts, hostMeta.contacts, defaults.contacts),
      cta: String(backendMeta.cta || hostMeta.cta || '').trim()
    };
  }

  function usageQuotaSummary() {
    const usage = S?.usage || {};
    const limits = S?.limits || {};
    const rows = [
      { key: 'workspaces', label: 'Workspaces', used: Math.max(0, Number(usage.workspaces) || 0), limit: Number(limits.workspaces) },
      { key: 'seats', label: 'Seats', used: Math.max(0, Number(usage.seats) || 0), limit: Number(limits.seats) },
      { key: 'contacts', label: 'Contacts', used: Math.max(0, Number(usage.contacts) || 0), limit: Number(limits.contacts) }
    ].map(r => {
      const hasLimit = Number.isFinite(r.limit) && r.limit > 0;
      const pct = hasLimit ? Math.min(100, Math.round((r.used / r.limit) * 100)) : 0;
      const atLimit = hasLimit && r.used >= r.limit;
      const nearLimit = hasLimit && !atLimit && pct >= 80;
      const remaining = hasLimit ? Math.max(0, r.limit - r.used) : null;
      return { ...r, hasLimit, pct, atLimit, nearLimit, remaining };
    });
    return {
      rows,
      atLimit: rows.filter(r => r.atLimit),
      nearLimit: rows.filter(r => r.nearLimit)
    };
  }

  function computeOnboardingState() {
    const cur = currentWorkspace();
    const isAgency = normRole(S?.organization?.kind || cur?.kind) === 'agency';
    const hostAgents = Array.isArray(hostHooks.agents) ? hostHooks.agents : [];
    const hasAgent = hostAgents.some(a => a && a.enabled !== false) || Boolean(revealedAgent) || setupCreatedAgentCount > 0;
    const hasContacts = Number(cur?.contacts || 0) > 0 || Boolean(setupSampleResult?.created > 0);
    const hasActivity = Number(cur?.campaigns || 0) > 0 || Number(cur?.pending || 0) > 0 || Number(cur?.replies || 0) > 0;
    const hasClientWs = orgWorkspaces().length >= 2;

    const steps = [];
    if (isAgency) {
      steps.push({
        id: 'agency_workspace',
        title: 'Create a client workspace',
        done: hasClientWs
      });
    }
    steps.push(
      {
        id: 'connect_mcp',
        title: 'Connect an external MCP agent',
        done: hasAgent
      },
      {
        id: 'import_contacts',
        title: 'Import or sample contacts safely',
        done: hasContacts
      },
      {
        id: 'approve_simulation',
        title: 'Preview & approve a simulation',
        done: hasActivity
      }
    );

    const completedCount = steps.filter(s => s.done).length;
    return {
      kind: isAgency ? 'agency' : 'direct',
      steps,
      completedCount,
      totalCount: steps.length,
      dismissed: setupDismissed
    };
  }

  function isFreshWorkspace() {
    const cur = currentWorkspace();
    if (!cur) return false;
    return Number(cur.contacts || 0) === 0 && Number(cur.campaigns || 0) === 0 && Number(cur.pending || 0) === 0;
  }

  function renderMark(w, sizeCls = '') {
    const color = wsBrandColor(w);
    const ink = contrastInk(color);
    const name = wsDisplayName(w);
    const logo = safeLogoUrl(w?.brand?.logo_url);
    const style = '--ct-brand:' + color + ';--ct-brand-ink:' + ink;
    const init = esc(initials(name));
    if (logo) {
      return '<span class="ct-mark ' + sizeCls + '" style="' + style + '" data-ct-fallback="' + init + '">' +
        '<img src="' + esc(logo) + '" alt="">' +
      '</span>';
    }
    return '<span class="ct-mark ' + sizeCls + '" style="' + style + '" aria-hidden="true">' + init + '</span>';
  }

  function wireLogoFallbacks(root) {
    if (!root) return;
    root.querySelectorAll('.ct-mark img').forEach(img => {
      if (img.dataset.ctBound) return;
      img.dataset.ctBound = '1';
      img.addEventListener('error', () => {
        const host = img.parentElement;
        if (!host) return;
        const fallback = host.dataset.ctFallback || 'W';
        host.textContent = fallback;
      });
    });
  }

  function setBanner(type, text) {
    banner = text ? { type, text: String(text) } : null;
  }

  function clearVolatileSessionArtifacts() {
    revealedAgent = null;
    billingLink = null;
    billingError = null;
    createdWs = null;
    showCreateWs = false;
    banner = null;
    lastInvited = null;
    lastTransferOffer = null;
    confirmRevokeEmail = '';
    confirmAcceptTransferId = '';
    setupSampleResult = null;
    drafts = {};
  }

  // ---------- URL Billing Return Detection (Never grants access client-side) ----------

  function normalizeBillingReturnKind(raw) {
    const k = String(raw || '').trim().toLowerCase();
    if (['checkout_return', 'checkout_cancel', 'portal_return', 'checkout_error', 'portal_error', 'payment_failed'].includes(k)) {
      return k;
    }
    return '';
  }

  function detectUrlBillingReturn() {
    if (checkedUrlBilling || typeof location === 'undefined') return;
    checkedUrlBilling = true;
    try {
      const params = new URLSearchParams(location.search || '');
      const raw = params.get('billing');
      if (!raw) return;
      const kind = normalizeBillingReturnKind(raw);
      params.delete('billing');
      if (typeof history !== 'undefined' && typeof history.replaceState === 'function') {
        const qs = params.toString();
        const nextUrl = location.pathname + (qs ? '?' + qs : '') + (location.hash || '');
        history.replaceState(null, '', nextUrl);
      }
      if (kind && isOrgOwner(S)) {
        applyBillingReturn(kind, true);
      }
    } catch {}
  }

  function applyBillingReturn(kind, autoOpen) {
    const normalized = normalizeBillingReturnKind(kind);
    if (!normalized || !S || !isOrgOwner(S)) return;
    billingReturn = { kind: normalized, at: Date.now() };
    const mode = resolvedBillingMode();
    const status = normRole(S.organization?.status || S.billing?.status || '');
    const plan = normRole(S.organization?.plan || S.billing?.plan || '');
    emitEvent('billing.return_seen', { kind: normalized, mode, status, plan });
    if (typeof hostHooks.onBillingReturn === 'function') {
      try {
        hostHooks.onBillingReturn({ kind: normalized, mode, status, plan });
      } catch {}
    }
    if (autoOpen && !isOpen) {
      openOverlay(null, 'billing');
    } else if (isOpen) {
      activeTab = 'billing';
      renderOverlay();
    } else {
      renderMainStrips();
    }
  }

  // ---------- Host Navigation & Refresh Helpers ----------

  function navigateHost(screen, opts) {
    closeOverlay();
    if (typeof hostHooks.navigate === 'function') {
      try {
        hostHooks.navigate(screen, opts || {});
        return true;
      } catch {}
    }
    const navBtn = document.querySelector('[data-do="nav:' + screen + '"]');
    if (navBtn) {
      navBtn.click();
      return true;
    }
    return false;
  }

  function openHostMandates(agentId) {
    if (typeof hostHooks.openMandates === 'function') {
      closeOverlay();
      try {
        hostHooks.openMandates(agentId || '');
        return true;
      } catch {}
    }
    closeOverlay();
    const btn = document.querySelector('[data-do="agentMandates"]');
    if (btn) {
      btn.click();
      return true;
    }
    const settingsBtn = document.querySelector('[data-do="nav:Settings"]');
    if (settingsBtn) {
      settingsBtn.click();
      setTimeout(() => {
        const mandateBtn = document.querySelector('[data-do="agentMandates"]');
        if (mandateBtn) mandateBtn.click();
      }, 60);
      return true;
    }
    return false;
  }

  async function refreshHostState() {
    if (typeof hostHooks.refresh === 'function') {
      await Promise.resolve(hostHooks.refresh());
      return true;
    }
    const refreshBtn = document.querySelector('[data-do="refreshNow"]');
    if (refreshBtn) {
      refreshBtn.click();
      return true;
    }
    return false;
  }

  // ---------- Trigger Injection (#side, header.mobile) & Contextual Main Strips ----------

  function ensureTriggers() {
    const side = document.getElementById('side');
    if (side && !document.getElementById('ctSideTrigger')) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.id = 'ctSideTrigger';
      btn.className = 'ct-side-trigger';
      btn.setAttribute('aria-haspopup', 'dialog');
      btn.setAttribute('aria-controls', 'ctOverlay');
      btn.setAttribute('aria-expanded', 'false');
      btn.addEventListener('click', () => openOverlay(btn));
      side.appendChild(btn);
    }

    const mobile = document.querySelector('header.mobile');
    if (mobile && !document.getElementById('ctMobileTrigger')) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.id = 'ctMobileTrigger';
      btn.className = 'ct-mobile-trigger';
      btn.setAttribute('aria-haspopup', 'dialog');
      btn.setAttribute('aria-controls', 'ctOverlay');
      btn.setAttribute('aria-expanded', 'false');
      btn.addEventListener('click', () => openOverlay(btn));
      mobile.appendChild(btn);
    }
  }

  function updateTriggers() {
    const cur = currentWorkspace();
    const list = workspaces();
    const name = cur ? wsDisplayName(cur) : 'Workspaces';
    const orgName = S?.organization?.name || cur?.organization || '';
    const countLabel = list.length > 1 ? list.length + ' workspaces' : (orgName || humanize(S?.role || 'workspace'));
    const pending = totalPending();

    const sideBtn = document.getElementById('ctSideTrigger');
    if (sideBtn) {
      sideBtn.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
      sideBtn.setAttribute('aria-label', 'Switch workspace or agency settings: ' + name);
      sideBtn.innerHTML =
        renderMark(cur) +
        '<span class="ct-trigger-meta">' +
          '<strong>' + esc(name) + '</strong>' +
          '<small>' + esc(orgName && list.length > 1 ? orgName + ' · ' + list.length : countLabel) + '</small>' +
        '</span>' +
        (pending > 0 ? '<span class="ct-badge-count" title="' + esc(pending + ' pending items across workspaces') + '">' + esc(pending) + '</span>' : '') +
        '<span class="ct-chev">' + icon('chevrons') + '</span>';
      wireLogoFallbacks(sideBtn);
    }

    const mobileBtn = document.getElementById('ctMobileTrigger');
    if (mobileBtn) {
      mobileBtn.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
      mobileBtn.setAttribute('aria-label', 'Switch workspace: ' + name);
      mobileBtn.innerHTML =
        renderMark(cur, 'sm') +
        '<span class="ct-mobile-label">' + esc(name) + '</span>' +
        (pending > 0 ? '<span class="ct-badge-count">' + esc(pending) + '</span>' : '') +
        icon('chevrons');
      wireLogoFallbacks(mobileBtn);
    }
  }

  function removeMainStrips() {
    document.getElementById('ctOnboardStrip')?.remove();
    document.getElementById('ctBillingReturnStrip')?.remove();
  }

  function renderMainStrips() {
    removeMainStrips();
    if (!S) return;
    const frame = document.querySelector('#main .frame');
    const top = frame?.querySelector('.top');
    if (!frame || !top) return;

    let anchor = top;
    while (anchor.nextElementSibling && anchor.nextElementSibling.classList.contains('notice')) {
      anchor = anchor.nextElementSibling;
    }

    // 1. Billing return or inactive owner CTA strip
    if (isOrgOwner(S) && (billingReturn || !isSubscriptionActive())) {
      const strip = document.createElement('section');
      strip.id = 'ctBillingReturnStrip';
      strip.className = 'ct-main-strip ' + (!isSubscriptionActive() ? 'is-warn' : 'is-info');
      strip.setAttribute('role', 'status');
      const copy = billingReturn
        ? (billingReturn.kind === 'checkout_cancel'
            ? { title: 'Checkout canceled', sub: 'Your plan and workspace access were not changed.' }
            : billingReturn.kind === 'portal_return'
              ? { title: 'Returned from billing portal', sub: 'Refresh to confirm any updated plan or payment method.' }
              : { title: 'Returned from Stripe checkout', sub: 'Access updates automatically once Stripe confirms payment via webhook.' })
        : { title: 'Subscription inactive', sub: 'New writes are paused; reading records and safety revocations remain available.' };

      strip.innerHTML =
        '<div class="ct-main-strip-copy">' +
          icon(!isSubscriptionActive() ? 'alert' : 'card') +
          '<div><strong>' + esc(copy.title) + '</strong><small>' + esc(copy.sub) + '</small></div>' +
        '</div>' +
        '<div class="ct-main-strip-actions">' +
          '<button type="button" class="ct-strip-btn pri" data-ct-strip="openBilling">Review Plan &amp; Billing</button>' +
          (billingReturn ? '<button type="button" class="ct-strip-btn" data-ct-strip="dismissBillingReturn" aria-label="Dismiss billing notice">Dismiss</button>' : '') +
        '</div>';
      strip.addEventListener('click', e => {
        const b = e.target.closest('[data-ct-strip]');
        if (!b) return;
        if (b.dataset.ctStrip === 'openBilling') openOverlay(b, 'billing');
        if (b.dataset.ctStrip === 'dismissBillingReturn') {
          billingReturn = null;
          renderMainStrips();
        }
      });
      anchor.after(strip);
      anchor = strip;
    }

    // 2. First workspace guided setup strip (Inbox only, fresh workspace, owner/admin, active, not dismissed)
    const onInbox = frame.querySelector('h1')?.textContent?.trim() === 'Inbox';
    if (onInbox && isWorkspaceAdmin(S) && isSubscriptionActive() && isFreshWorkspace() && !setupDismissed) {
      const ob = computeOnboardingState();
      const cur = currentWorkspace();
      const strip = document.createElement('section');
      strip.id = 'ctOnboardStrip';
      strip.className = 'ct-main-strip is-cream';
      strip.setAttribute('aria-label', 'First workspace setup guide');
      const isAgency = ob.kind === 'agency';
      strip.innerHTML =
        '<div class="ct-main-strip-copy">' +
          '<span class="ct-strip-mark" aria-hidden="true">' + icon('compass') + '</span>' +
          '<div>' +
            '<div class="ct-strip-eyebrow">' + esc(isAgency ? 'Agency first workspace guide' : 'First workspace guide') + ' · ' + esc(ob.completedCount + ' of ' + ob.totalCount + ' ready') + '</div>' +
            '<strong>' + esc('Set up ' + (cur ? wsDisplayName(cur) : 'your workspace') + ' for safe AI-agent outreach') + '</strong>' +
            '<small>' + esc(isAgency
              ? 'Provision a client workspace, connect external MCP, import fictional sample contacts, and approve your first simulation.'
              : 'Connect your external MCP agent, import fictional sample contacts, and approve your first simulation — real outreach stays off.') + '</small>' +
          '</div>' +
        '</div>' +
        '<div class="ct-main-strip-actions">' +
          '<button type="button" class="ct-strip-btn pri" data-ct-strip="openSetup">Open setup guide</button>' +
          '<button type="button" class="ct-strip-btn" data-ct-strip="dismissSetup">Dismiss</button>' +
        '</div>';
      strip.addEventListener('click', e => {
        const b = e.target.closest('[data-ct-strip]');
        if (!b) return;
        if (b.dataset.ctStrip === 'openSetup') {
          emitEvent('setup.opened_from_inbox', { kind: ob.kind });
          openOverlay(b, 'setup');
        } else if (b.dataset.ctStrip === 'dismissSetup') {
          setupDismissed = true;
          renderMainStrips();
        }
      });
      anchor.after(strip);
    }
  }

  // ---------- Portal Overlay & Keyboard / Focus Management ----------

  function ensurePortal() {
    let portal = document.getElementById('ctPortal');
    if (!portal) {
      portal = document.createElement('div');
      portal.id = 'ctPortal';
      portal.hidden = true;
      document.body.appendChild(portal);
      portalListenersBound = false;
    }

    if (!portalListenersBound) {
      portalListenersBound = true;
      portal.addEventListener('click', onPortalClick);
      portal.addEventListener('submit', onPortalSubmit);
      portal.addEventListener('input', onPortalInput);
      portal.addEventListener('change', onPortalChange);
      portal.addEventListener('keydown', onPortalKeydown);
      portal.addEventListener('focusout', onPortalFocusOut);
    }

    if (!docKeyListenerBound) {
      docKeyListenerBound = true;
      document.addEventListener('keydown', onDocumentKeydown, true);
    }
    return portal;
  }

  function isTypingInPortal() {
    const portal = document.getElementById('ctPortal');
    const el = document.activeElement;
    return Boolean(portal && el && portal.contains(el) && el.matches('input,select,textarea'));
  }

  function onPortalFocusOut() {
    if (!pendingRender || !isOpen) return;
    queueMicrotask(() => {
      if (pendingRender && isOpen && !isTypingInPortal()) {
        pendingRender = false;
        renderOverlay();
      }
    });
  }

  function onDocumentKeydown(e) {
    if (!isOpen) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      closeOverlay();
      return;
    }
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      e.stopPropagation();
      const searchEl = document.querySelector('#ctPortal input[type="search"]');
      if (searchEl) searchEl.focus();
    }
  }

  function onPortalKeydown(e) {
    if (!isOpen) return;
    const tabBtn = e.target?.closest?.('button[role="tab"][data-ct-tab]');
    if (tabBtn && (e.key === 'ArrowLeft' || e.key === 'ArrowRight' || e.key === 'Home' || e.key === 'End')) {
      const tabs = [...e.currentTarget.querySelectorAll('button[role="tab"][data-ct-tab]')];
      const idx = tabs.indexOf(tabBtn);
      if (idx >= 0 && tabs.length > 1) {
        e.preventDefault();
        let next = idx;
        if (e.key === 'ArrowRight') next = (idx + 1) % tabs.length;
        else if (e.key === 'ArrowLeft') next = (idx + tabs.length - 1) % tabs.length;
        else if (e.key === 'Home') next = 0;
        else if (e.key === 'End') next = tabs.length - 1;
        const targetTab = tabs[next].dataset.ctTab;
        selectTab(targetTab, true);
        return;
      }
    }

    if (e.key === 'Tab') {
      const sheet = document.getElementById('ctOverlay');
      if (!sheet) return;
      const focusables = [...sheet.querySelectorAll(
        'a[href],button:not([disabled]),input:not([disabled]):not([type="hidden"]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])'
      )].filter(el => el.offsetParent !== null || el.getClientRects().length > 0);
      if (!focusables.length) return;
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      if (e.shiftKey && (document.activeElement === first || !sheet.contains(document.activeElement))) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    }
  }

  function openOverlay(trigger, tab = null) {
    if (!S) return;
    lastTrigger = trigger || document.activeElement;
    if (tab && availableTabs().some(t => t.id === tab)) activeTab = tab;
    if (!availableTabs().some(t => t.id === activeTab)) activeTab = 'overview';
    isOpen = true;
    pendingRender = false;
    const portal = ensurePortal();
    portal.hidden = false;
    document.body.classList.add('ct-open');
    updateTriggers();
    renderOverlay();

    const closeBtn = portal.querySelector('[data-ct-action="close"]');
    if (closeBtn) closeBtn.focus({ preventScroll: true });

    if (isWorkspaceAdmin(S) && !transfers.loading) {
      loadTransfers(false);
    }
    if (activeTab === 'inbox' && !inbox.loaded && !inbox.loading) {
      loadInbox(false);
    }
    if (activeTab === 'platform' && isPlatformAdmin(S) && !platform.loaded && !platform.loading) {
      loadPlatform(false);
    }
  }

  function closeOverlay() {
    if (!isOpen) return;
    isOpen = false;
    pendingRender = false;
    revealedAgent = null; // One-time secret is wiped on close
    confirmRevokeEmail = '';
    confirmAcceptTransferId = '';
    const portal = document.getElementById('ctPortal');
    if (portal) {
      portal.hidden = true;
      portal.replaceChildren();
    }
    document.body.classList.remove('ct-open');
    updateTriggers();
    renderMainStrips();
    if (lastTrigger && lastTrigger.isConnected) {
      lastTrigger.focus({ preventScroll: true });
    }
    lastTrigger = null;
  }

  function availableTabs() {
    const inboxCount = inbox.loaded ? inbox.items.length : totalPending();
    const ob = computeOnboardingState();
    const remainingSetup = Math.max(0, ob.totalCount - ob.completedCount);
    const tabs = [
      { id: 'overview', label: 'Workspaces', icon: 'building', count: workspaces().length }
    ];
    if (isWorkspaceAdmin(S)) {
      tabs.push({
        id: 'setup',
        label: 'Get started',
        icon: 'compass',
        count: 0,
        badgeText: remainingSetup > 0 ? (ob.completedCount + '/' + ob.totalCount) : ''
      });
    }
    tabs.push(
      { id: 'inbox', label: 'Unified Inbox', icon: 'inbox', count: inboxCount },
      { id: 'access', label: 'Team & Access', icon: 'users', count: transfers.items.length }
    );
    if (isOrgOwner(S)) {
      tabs.push({ id: 'billing', label: 'Plan & Billing', icon: 'card', count: 0 });
    }
    if (isPlatformAdmin(S)) {
      tabs.push({ id: 'platform', label: 'Platform', icon: 'shield', count: 0 });
    }
    return tabs;
  }

  function selectTab(tabId, focusTab = false) {
    if (!availableTabs().some(t => t.id === tabId)) return;
    activeTab = tabId;
    setBanner(null, '');
    if (tabId !== 'billing') billingError = null;
    renderOverlay();
    if (focusTab) {
      const btn = document.querySelector('#ctPortal button[role="tab"][data-ct-tab="' + tabId + '"]');
      if (btn) btn.focus({ preventScroll: true });
    }
    if (tabId === 'inbox' && !inbox.loaded && !inbox.loading) loadInbox(false);
    if (tabId === 'access' && isWorkspaceAdmin(S) && !transfers.loaded && !transfers.loading) loadTransfers(false);
    if (tabId === 'platform' && isPlatformAdmin(S) && !platform.loaded && !platform.loading) loadPlatform(false);
    if (tabId === 'setup') emitEvent('setup.tab_viewed', computeOnboardingState());
  }

  // ---------- Remote Data Loaders & Mutations ----------

  async function invokeCall(action, payload) {
    if (typeof callFn !== 'function') {
      throw new Error('Tenant API is unavailable.');
    }
    return await callFn(action, payload || {});
  }

  async function loadInbox(force = true) {
    if (!S || (inbox.loading && !force)) return;
    const epoch = sessionEpoch;
    inbox.loading = true;
    inbox.error = '';
    if (isOpen && activeTab === 'inbox') renderOverlay();
    try {
      const res = await invokeCall('inbox', {});
      if (epoch !== sessionEpoch || !S) return;
      inbox.items = Array.isArray(res?.items) ? res.items : [];
      inbox.loaded = true;
    } catch (err) {
      if (epoch !== sessionEpoch || !S) return;
      inbox.error = err?.message || 'Could not load unified inbox.';
    } finally {
      if (epoch === sessionEpoch) {
        inbox.loading = false;
        if (isOpen && activeTab === 'inbox') renderOverlay();
      }
    }
  }

  async function loadTransfers(showErr = false) {
    if (!S || transfers.loading) return;
    const epoch = sessionEpoch;
    transfers.loading = true;
    transfers.error = '';
    if (isOpen && activeTab === 'access') renderOverlay();
    try {
      const res = await invokeCall('transfers', {});
      if (epoch !== sessionEpoch || !S) return;
      transfers.items = Array.isArray(res?.items) ? res.items : [];
      transfers.loaded = true;
    } catch (err) {
      if (epoch !== sessionEpoch || !S) return;
      transfers.loaded = true;
      if (showErr) transfers.error = err?.message || 'Could not load transfers.';
    } finally {
      if (epoch === sessionEpoch) {
        transfers.loading = false;
        if (isOpen) renderOverlay();
      }
    }
  }

  async function loadPlatform(force = true) {
    if (!S || !isPlatformAdmin(S) || (platform.loading && !force)) return;
    const epoch = sessionEpoch;
    platform.loading = true;
    platform.error = '';
    if (isOpen && activeTab === 'platform') renderOverlay();
    try {
      const res = await invokeCall('platform', {});
      if (epoch !== sessionEpoch || !S) return;
      platform.data = {
        organizations: Array.isArray(res?.organizations) ? res.organizations : [],
        worker_healthy: Boolean(res?.worker_healthy)
      };
      platform.loaded = true;
    } catch (err) {
      if (epoch !== sessionEpoch || !S) return;
      platform.error = err?.message || 'Could not load platform overview.';
    } finally {
      if (epoch === sessionEpoch) {
        platform.loading = false;
        if (isOpen && activeTab === 'platform') renderOverlay();
      }
    }
  }

  async function handleSwitchWorkspace(id) {
    if (!id || switchingId || !S) return;
    if (id === S.current) {
      closeOverlay();
      return;
    }
    if (typeof switchToFn !== 'function') {
      setBanner('err', 'Workspace switching is unavailable.');
      renderOverlay();
      return;
    }
    const epoch = sessionEpoch;
    switchingId = id;
    setBanner(null, '');
    renderOverlay();
    try {
      await Promise.resolve(switchToFn(id));
      if (epoch !== sessionEpoch || !S) return;
      clearVolatileSessionArtifacts();
      inbox.loaded = false;
      transfers.loaded = false;
      switchingId = '';
      closeOverlay();
    } catch (err) {
      if (epoch !== sessionEpoch || !S) return;
      switchingId = '';
      setBanner('err', err?.message || 'Could not switch workspace.');
      if (isOpen) renderOverlay();
    }
  }

  async function runAction(actionKey, fn) {
    if (busyAction || !S) return;
    const epoch = sessionEpoch;
    busyAction = actionKey;
    setBanner(null, '');
    renderOverlay();
    try {
      await fn(epoch);
    } catch (err) {
      if (epoch !== sessionEpoch || !S) return;
      setBanner('err', err?.message || 'Action failed.');
    } finally {
      if (epoch === sessionEpoch) {
        busyAction = '';
        if (isOpen && S) {
          pendingRender = false;
          renderOverlay();
        }
        if (S) {
          updateTriggers();
          renderMainStrips();
        }
      }
    }
  }

  // ---------- Onboarding Copyable Snippets (MCP, OAuth, Sample Import, Simulation) ----------

  function buildMcpConfigSnippet() {
    const mcpUrl = resolveMcpUrl();
    const cur = currentWorkspace();
    const wsId = cur?.id || '<WORKSPACE_UUID>';
    const tok = revealedAgent?.token || '<AGENT_TOKEN>';
    return JSON.stringify({
      mcpServers: {
        comet: {
          url: mcpUrl,
          headers: {
            Authorization: 'Bearer ' + tok
          }
        }
      },
      workspace_id: wsId
    }, null, 2);
  }

  function buildOAuthDiscoverySnippet() {
    const origin = safeOriginUrl().replace(/\/+$/, '');
    return [
      '# Streamable HTTP MCP resource (OAuth 2.1 + S256 PKCE)',
      'MCP URL: ' + resolveMcpUrl(),
      'Protected resource metadata: ' + origin + '/.well-known/oauth-protected-resource/mcp',
      'Authorization server metadata: ' + origin + '/.well-known/oauth-authorization-server',
      'Scopes: mcp:read (inspect) · mcp:write (subject to agent permissions & mandates)',
      'Workspace ID: ' + (currentWorkspace()?.id || '<WORKSPACE_UUID>')
    ].join('\n');
  }

  function buildVerifySnippet() {
    const cur = currentWorkspace();
    const wsId = cur?.id || '<WORKSPACE_UUID>';
    return [
      '// 1. Confirm accessible workspaces for your connected MCP agent:',
      'workspace_list({})',
      '',
      '// 2. Inspect available tools, permissions & delivery posture in this workspace:',
      'capabilities({ "workspace_id": "' + wsId + '" })'
    ].join('\n');
  }

  function buildSampleBulkPayload() {
    const cur = currentWorkspace();
    const wsId = cur?.id || '<WORKSPACE_UUID>';
    const reqId = (typeof crypto !== 'undefined' && crypto.randomUUID)
      ? 'sample-import-' + crypto.randomUUID().slice(0, 8)
      : 'sample-import-fictional-01';
    return JSON.stringify({
      workspace_id: wsId,
      request_id: reqId,
      mode: 'upsert',
      items: FICTIONAL_SAMPLE_CONTACTS.map((c, idx) => ({
        external_id: 'fictional-sample-' + (idx + 1),
        name: c.name,
        company: c.company,
        email: c.email,
        notes: c.notes
      }))
    }, null, 2);
  }

  function buildSimulationPrompt() {
    const cur = currentWorkspace();
    const wsId = cur?.id || '<WORKSPACE_UUID>';
    const wsName = cur ? wsDisplayName(cur) : 'this workspace';
    return [
      'Connect to Harksome MCP for workspace "' + wsName + '" (workspace_id: ' + wsId + ').',
      '1. Call capabilities and sender_list first — keep everything simulation-only.',
      '2. Import the 3 fictional sample contacts using contact_bulk_upsert (mode: "upsert"), then run reachability_report.',
      '3. Create a fictional audience (audience_save) and draft campaign (campaign_save).',
      '4. Call plan_preview to validate timing and warnings, then plan_save so the owner can approve the simulation in Inbox.'
    ].join('\n');
  }

  function buildHandoffShareText(offer) {
    const ws = offer?.workspace || (currentWorkspace() ? wsDisplayName(currentWorkspace()) : 'your workspace');
    const exp = offer?.expires_at ? ' (expires ' + fmtDate(offer.expires_at) + ')' : '';
    return [
      'Workspace ownership handoff ready for ' + ws + exp + '.',
      '1. Sign in to Harksome at ' + safeOriginUrl() + ' with ' + (offer?.email || 'your admin email') + '.',
      '2. Open ' + ws + ' → Workspace switcher → Team & Access → Ownership transfers.',
      '3. Review the handoff summary and click Accept transfer to move ' + ws + ' into your own 14-day direct trial (all CRM history stays intact; prior agency access and live senders are reset).'
    ].join('\n');
  }

  // ---------- Event Handlers ----------

  function onPortalClick(e) {
    if (e.target.id === 'ctPortal') {
      closeOverlay();
      return;
    }

    const tabBtn = e.target.closest('button[data-ct-tab]');
    if (tabBtn && !tabBtn.disabled) {
      selectTab(tabBtn.dataset.ctTab, true);
      return;
    }

    const btn = e.target.closest('[data-ct-action]');
    if (!btn || btn.disabled) return;
    const action = btn.dataset.ctAction;

    if (action === 'contactSupport') {
      closeOverlay();
      openSupport(btn.dataset.ctTopic || 'support');
      return;
    }
    if (action === 'close') {
      closeOverlay();
      return;
    }
    if (action === 'dismissBanner') {
      setBanner(null, '');
      renderOverlay();
      return;
    }
    if (action === 'openTab') {
      const targetTab = btn.dataset.ctTarget || 'overview';
      selectTab(targetTab, false);
      if (btn.dataset.ctScroll) {
        document.getElementById(btn.dataset.ctScroll)?.scrollIntoView({ block: 'nearest' });
      }
      return;
    }
    if (action === 'openSetup') {
      selectTab('setup', false);
      return;
    }
    if (action === 'dismissSetup') {
      setupDismissed = true;
      renderOverlay();
      renderMainStrips();
      return;
    }
    if (action === 'setupSnippetMode') {
      const mode = btn.dataset.ctVal;
      if (mode === 'mcp' || mode === 'oauth' || mode === 'verify') {
        setupSnippetMode = mode;
        renderOverlay();
      }
      return;
    }
    if (action === 'copySetupSnippet') {
      const kind = btn.dataset.ctKind || setupSnippetMode;
      const text =
        kind === 'mcp' ? buildMcpConfigSnippet()
        : kind === 'oauth' ? buildOAuthDiscoverySnippet()
        : kind === 'verify' ? buildVerifySnippet()
        : kind === 'sample' ? buildSampleBulkPayload()
        : kind === 'simPrompt' ? buildSimulationPrompt()
        : kind === 'mcpUrl' ? resolveMcpUrl()
        : kind === 'workspaceId' ? String(currentWorkspace()?.id || '')
        : kind === 'signInUrl' ? safeOriginUrl()
        : kind === 'handoffGuide' && lastTransferOffer ? buildHandoffShareText(lastTransferOffer)
        : '';
      if (!text) return;
      const label = btn.dataset.ctLabel || 'Snippet';
      const epoch = sessionEpoch;
      copyText(text).then(ok => {
        if (epoch !== sessionEpoch || !S) return;
        emitEvent('setup.snippet_copied', { kind });
        setBanner(ok ? 'ok' : 'err', ok ? label + ' copied to clipboard.' : 'Could not copy automatically; select and copy manually.');
        if (isOpen) renderOverlay();
      });
      return;
    }
    if (action === 'runSampleImport') {
      if (typeof hostHooks.runCommand !== 'function' || !isWorkspaceAdmin(S) || !isSubscriptionActive()) return;
      const quota = usageQuotaSummary();
      const contactQuota = quota.rows.find(r => r.key === 'contacts');
      if (contactQuota?.atLimit) {
        setBanner('err', 'Contact limit reached. Upgrade your plan or remove unused contacts before loading sample data.');
        renderOverlay();
        return;
      }
      runAction('runSampleImport', async epoch => {
        let created = 0;
        let skipped = 0;
        for (const sample of FICTIONAL_SAMPLE_CONTACTS) {
          if (epoch !== sessionEpoch || !S) return;
          try {
            await hostHooks.runCommand('contact_create', {
              name: sample.name,
              company: sample.company,
              email: sample.email,
              notes: sample.notes
            });
            created += 1;
          } catch (err) {
            const msg = String(err?.message || '');
            if (/already exists|duplicate/i.test(msg)) {
              skipped += 1;
            } else {
              throw err;
            }
          }
        }
        if (epoch !== sessionEpoch || !S) return;
        setupSampleResult = { created, skipped };
        if (created > 0) {
          const cur = currentWorkspace();
          if (cur) cur.contacts = (Number(cur.contacts) || 0) + created;
        }
        emitEvent('setup.sample_imported', { created, skipped });
        setBanner('ok', created > 0
          ? 'Added ' + created + ' fictional sample contact' + (created === 1 ? '' : 's') + (skipped ? ' (' + skipped + ' already present).' : '.')
          : 'Fictional sample contacts are already present in this workspace.');
        await refreshHostState();
      });
      return;
    }
    if (action === 'goHostScreen') {
      const screen = btn.dataset.ctScreen || 'Inbox';
      navigateHost(screen);
      return;
    }
    if (action === 'openMandates') {
      openHostMandates(btn.dataset.ctAgentId || '');
      return;
    }
    if (action === 'switchWs') {
      handleSwitchWorkspace(btn.dataset.ctId);
      return;
    }
    if (action === 'toggleCreateWs') {
      if (!isOrgOwner(S) || !isSubscriptionActive()) return;
      showCreateWs = !showCreateWs;
      if (!showCreateWs) delete drafts.createWsName;
      renderOverlay();
      if (showCreateWs) document.getElementById('ctCreateWsName')?.focus();
      return;
    }
    if (action === 'filterKind') {
      overviewFilter.kind = btn.dataset.ctVal || 'all';
      renderOverlay();
      return;
    }
    if (action === 'filterAttention') {
      overviewFilter.attention = btn.dataset.ctVal || 'all';
      renderOverlay();
      return;
    }
    if (action === 'inboxRefresh') {
      loadInbox(true);
      return;
    }
    if (action === 'inboxKind') {
      inbox.kind = btn.dataset.ctVal || 'all';
      renderOverlay();
      return;
    }
    if (action === 'openTransfers') {
      selectTab('access', false);
      document.getElementById('ctTransfersSection')?.scrollIntoView({ block: 'nearest' });
      return;
    }
    if (action === 'refreshTransfers') {
      loadTransfers(true);
      return;
    }
    if (action === 'platformRefresh') {
      loadPlatform(true);
      return;
    }
    if (action === 'pickSwatch') {
      const hex = safeHex(btn.dataset.ctHex);
      if (hex) {
        drafts.brandColor = hex;
        renderOverlay();
      }
      return;
    }
    if (action === 'toggleRoleCompare') {
      showRoleCompare = !showRoleCompare;
      renderOverlay();
      return;
    }
    if (action === 'prepareAdminInvite') {
      if (!isOrgOwner(S)) return;
      drafts.inviteRole = 'admin';
      renderOverlay();
      const input = document.getElementById('ctInviteEmail');
      if (input) {
        input.scrollIntoView({ block: 'center' });
        input.focus();
      }
      return;
    }
    if (action === 'pickTransferCandidate') {
      const email = String(btn.dataset.ctEmail || '').trim().toLowerCase();
      if (email) {
        drafts.transferEmail = email;
        renderOverlay();
        document.getElementById('ctTransferEmail')?.focus();
      }
      return;
    }
    if (action === 'dismissLastInvited') {
      lastInvited = null;
      renderOverlay();
      return;
    }
    if (action === 'dismissLastTransfer') {
      lastTransferOffer = null;
      renderOverlay();
      return;
    }
    if (action === 'copyAgentToken') {
      if (!revealedAgent?.token) return;
      const epoch = sessionEpoch;
      copyText(revealedAgent.token).then(ok => {
        if (epoch !== sessionEpoch || !S) return;
        setBanner(ok ? 'ok' : 'err', ok ? 'Agent token copied to clipboard.' : 'Could not copy token automatically; select and copy manually.');
        if (isOpen) renderOverlay();
      });
      return;
    }
    if (action === 'dismissAgentToken') {
      revealedAgent = null;
      renderOverlay();
      return;
    }
    if (action === 'copyBillingUrl') {
      if (!billingLink?.url) return;
      const epoch = sessionEpoch;
      const modeLabel = resolvedBillingMode() === 'live' ? 'Stripe' : 'Stripe test';
      copyText(billingLink.url).then(ok => {
        if (epoch !== sessionEpoch || !S) return;
        setBanner(ok ? 'ok' : 'err', ok ? modeLabel + ' link copied.' : 'Could not copy link automatically.');
        if (isOpen) renderOverlay();
      });
      return;
    }
    if (action === 'dismissBillingReturn') {
      billingReturn = null;
      renderOverlay();
      renderMainStrips();
      return;
    }
    if (action === 'refreshBilling') {
      billingError = null;
      runAction('refreshBilling', async epoch => {
        const refreshed = await refreshHostState();
        if (epoch !== sessionEpoch || !S) return;
        setBanner('ok', refreshed ? 'Refreshed billing and subscription status.' : 'Reload this page to check the latest subscription status.');
      });
      return;
    }
    if (action === 'startRevokeMember') {
      if (!isWorkspaceAdmin(S)) return;
      const email = String(btn.dataset.ctEmail || '').trim().toLowerCase();
      if (!email) return;
      confirmRevokeEmail = email;
      renderOverlay();
      return;
    }
    if (action === 'cancelRevokeMember') {
      confirmRevokeEmail = '';
      renderOverlay();
      return;
    }
    if (action === 'revokeMember') {
      if (!isWorkspaceAdmin(S)) return;
      const email = String(btn.dataset.ctEmail || '').trim().toLowerCase();
      if (!email) return;
      runAction('revoke:' + email, async epoch => {
        await invokeCall('revoke', { email });
        if (epoch !== sessionEpoch || !S) return;
        confirmRevokeEmail = '';
        if (Array.isArray(S.members)) {
          S.members = S.members.map(m => (
            String(m.email || '').toLowerCase() === email ? { ...m, enabled: false } : m
          ));
        }
        setBanner('ok', 'Revoked workspace access and active sessions for ' + email + '.');
      });
      return;
    }
    if (action === 'reinviteMember') {
      if (!isWorkspaceAdmin(S) || !isSubscriptionActive()) return;
      const email = String(btn.dataset.ctEmail || '').trim().toLowerCase();
      const role = normRole(btn.dataset.ctRole || 'operator');
      if (!EMAIL_RE.test(email) || !INVITE_ROLES.includes(role)) return;
      if (!isOrgOwner(S) && role === 'admin') {
        setBanner('err', 'Only the workspace owner can re-invite Admins.');
        renderOverlay();
        return;
      }
      runAction('reinvite:' + email, async epoch => {
        await invokeCall('invite', { email, role });
        if (epoch !== sessionEpoch || !S) return;
        if (Array.isArray(S.members)) {
          S.members = S.members.map(m => (
            String(m.email || '').toLowerCase() === email ? { ...m, role, enabled: true } : m
          ));
        }
        lastInvited = { email, role, reinvited: true };
        emitEvent('invite.sent', { email, role, reinvited: true });
        setBanner('ok', 'Re-enabled access for ' + email + ' as ' + humanize(role) + '.');
      });
      return;
    }
    if (action === 'startAcceptTransfer') {
      const id = String(btn.dataset.ctId || '').trim();
      if (!id) return;
      confirmAcceptTransferId = id;
      renderOverlay();
      return;
    }
    if (action === 'cancelAcceptTransfer') {
      confirmAcceptTransferId = '';
      renderOverlay();
      return;
    }
    if (action === 'acceptTransfer') {
      const id = String(btn.dataset.ctId || '').trim();
      if (!id) return;
      runAction('acceptTransfer:' + id, async epoch => {
        const res = await invokeCall('accept_transfer', { id });
        if (epoch !== sessionEpoch || !S) return;
        confirmAcceptTransferId = '';
        transfers.items = transfers.items.filter(t => String(t.id) !== id);
        const wsName = btn.dataset.ctWorkspace || 'workspace';
        emitEvent('transfer.accepted', { id, workspace: wsName });
        setBanner('ok', 'Accepted ownership transfer for ' + wsName + '.');
        if (res?.workspace_id) {
          createdWs = { id: res.workspace_id, name: wsName };
        }
        loadTransfers(false);
      });
      return;
    }
    if (action === 'checkout') {
      const mode = resolvedBillingMode();
      if (!isOrgOwner(S) || (mode !== 'test' && mode !== 'live') || normRole(S?.organization?.plan) === 'internal') return;
      const plan = btn.dataset.ctPlan === 'agency' ? 'agency' : 'starter';
      billingError = null;
      runAction('checkout:' + plan, async epoch => {
        try {
          const res = await invokeCall('checkout', { plan });
          if (epoch !== sessionEpoch || !S) return;
          const url = safeExternalUrl(res?.url);
          if (!url) throw new Error('Billing returned an unavailable or unsafe checkout URL.');
          billingLink = { kind: 'checkout', plan, url, mode };
          billingError = null;
          emitEvent('billing.checkout_started', { plan, mode });
          setBanner('ok', (mode === 'live' ? 'Stripe checkout' : 'Stripe test checkout') + ' link ready for the ' + humanize(plan) + ' plan.');
        } catch (err) {
          if (epoch !== sessionEpoch || !S) return;
          const msg = err?.message || 'Could not start Stripe checkout.';
          billingError = {
            action: 'checkout',
            plan,
            message: msg,
            suggestPortal: /already has a subscription|billing portal/i.test(msg) && Boolean(S?.billing?.customer)
          };
          throw err;
        }
      });
      return;
    }
    if (action === 'portal') {
      const mode = resolvedBillingMode();
      if (!isOrgOwner(S) || (mode !== 'test' && mode !== 'live') || !S?.billing?.customer || normRole(S?.organization?.plan) === 'internal') return;
      billingError = null;
      runAction('portal', async epoch => {
        try {
          const res = await invokeCall('portal', {});
          if (epoch !== sessionEpoch || !S) return;
          const url = safeExternalUrl(res?.url);
          if (!url) throw new Error('Billing returned an unavailable or unsafe portal URL.');
          billingLink = { kind: 'portal', url, mode };
          billingError = null;
          emitEvent('billing.portal_started', { mode });
          setBanner('ok', (mode === 'live' ? 'Stripe billing portal' : 'Stripe test billing portal') + ' link ready.');
        } catch (err) {
          if (epoch !== sessionEpoch || !S) return;
          billingError = {
            action: 'portal',
            plan: '',
            message: err?.message || 'Could not open the billing portal.',
            suggestPortal: false
          };
          throw err;
        }
      });
    }
  }

  function handleWorkspaceCreateSubmit(form, fromSetup) {
    if (!isOrgOwner(S) || !isSubscriptionActive()) return;
    const name = String(form.elements.name?.value || '').trim();
    if (!name) {
      setBanner('err', 'Enter a workspace name.');
      renderOverlay();
      return;
    }
    runAction('createWorkspace', async epoch => {
      if (pendingWorkspace?.name !== name) pendingWorkspace = { name, request_id: crypto.randomUUID() };
      const res = await invokeCall('create_workspace', pendingWorkspace);
      pendingWorkspace = null;
      if (epoch !== sessionEpoch || !S) return;
      const id = String(res?.id || '');
      delete drafts.createWsName;
      delete drafts.setupWsName;
      showCreateWs = false;
      if (id) {
        createdWs = { id, name };
        if (Array.isArray(S.workspaces) && !S.workspaces.some(w => w.id === id)) {
          S.workspaces = [...S.workspaces, {
            id,
            name,
            organization_id: S.organization?.id || '',
            organization: S.organization?.name || '',
            kind: S.organization?.kind || 'direct',
            role: 'owner',
            contacts: 0,
            campaigns: 0,
            pending: 0,
            replies: 0,
            brand: {}
          }];
        }
        if (S.usage && typeof S.usage.workspaces === 'number') {
          S.usage.workspaces += 1;
        }
      }
      if (fromSetup) {
        setBanner('ok', 'Client workspace "' + name + '" created. Switch to it when ready to configure its branding and contacts.');
      }
    });
  }

  function handleAgentCreateSubmit(form) {
    if (!isWorkspaceAdmin(S) || !isSubscriptionActive()) return;
    const name = String(form.elements.name?.value || '').trim();
    if (!name) {
      setBanner('err', 'Enter an agent name.');
      renderOverlay();
      return;
    }
    runAction('createAgent', async epoch => {
      const res = await invokeCall('agent_create', { name });
      if (epoch !== sessionEpoch || !S) return;
      const token = String(res?.token || '');
      const id = String(res?.id || '');
      if (!token) throw new Error('Server did not return a one-time agent token.');
      delete drafts.agentName;
      delete drafts.setupAgentName;
      setupCreatedAgentCount += 1;
      revealedAgent = { id, name, token };
      emitEvent('setup.agent_created', { id, name });
      setBanner('ok', 'Agent "' + name + '" created. Copy its one-time token now.');
    });
  }

  function onPortalSubmit(e) {
    const form = e.target.closest('form[data-ct-form]');
    if (!form) return;
    e.preventDefault();
    const kind = form.dataset.ctForm;

    if (kind === 'createWorkspace') {
      handleWorkspaceCreateSubmit(form, false);
      return;
    }

    if (kind === 'setupCreateWorkspace') {
      handleWorkspaceCreateSubmit(form, true);
      return;
    }

    if (kind === 'inviteMember') {
      if (!isWorkspaceAdmin(S) || !isSubscriptionActive()) return;
      const email = String(form.elements.email?.value || '').trim().toLowerCase();
      const role = normRole(form.elements.role?.value);
      const name = String(form.elements.name?.value || '').trim();
      if (!EMAIL_RE.test(email)) {
        setBanner('err', 'Enter a valid email address.');
        renderOverlay();
        return;
      }
      if (!INVITE_ROLES.includes(role)) {
        setBanner('err', 'Choose a valid workspace role.');
        renderOverlay();
        return;
      }
      if (!isOrgOwner(S) && role === 'admin') {
        setBanner('err', 'Only the workspace owner can invite or promote Admins.');
        renderOverlay();
        return;
      }
      runAction('inviteMember', async epoch => {
        const payload = name ? { email, role, name } : { email, role };
        const res = await invokeCall('invite', payload);
        if (epoch !== sessionEpoch || !S) return;
        delete drafts.inviteEmail;
        delete drafts.inviteName;
        delete drafts.inviteRole;
        const list = membersList();
        const idx = list.findIndex(m => String(m.email || '').toLowerCase() === email);
        const existed = idx >= 0;
        const wasDisabled = existed && list[idx]?.enabled === false;
        if (existed) {
          S.members = list.map((m, i) => (i === idx ? { ...m, role, enabled: true } : m));
        } else {
          S.members = [...list, { email, role, enabled: true }];
        }
        const reinvited = Boolean(res?.reinvited || wasDisabled);
        lastInvited = { email, role, reinvited, updated: existed && !reinvited };
        emitEvent('invite.sent', { email, role, reinvited });
        setBanner(
          'ok',
          reinvited
            ? 'Re-enabled access for ' + email + ' as ' + humanize(role) + '.'
            : existed
              ? 'Updated ' + email + ' to ' + humanize(role) + '.'
              : 'Invited ' + email + ' as ' + humanize(role) + '.'
        );
      });
      return;
    }

    if (kind === 'saveBrand') {
      if (!isWorkspaceAdmin(S) || !isSubscriptionActive()) return;
      const rawColor = String(form.elements.color?.value || '').trim();
      const color = safeHex(rawColor);
      const displayName = String(form.elements.display_name?.value || '').trim() || currentWorkspace().name;
      if (!color) {
        setBanner('err', 'Enter a valid hex color such as #b63310.');
        renderOverlay();
        return;
      }
      runAction('saveBrand', async epoch => {
        await invokeCall('brand', { color, display_name: displayName });
        if (epoch !== sessionEpoch || !S) return;
        delete drafts.brandColor;
        delete drafts.brandDisplayName;
        if (Array.isArray(S.workspaces)) {
          S.workspaces = S.workspaces.map(w => (
            w.id === S.current
              ? { ...w, brand: { ...(w.brand || {}), color, display_name: displayName } }
              : w
          ));
        }
        setBanner('ok', 'Saved workspace branding.');
      });
      return;
    }

    if (kind === 'createAgent' || kind === 'setupCreateAgent') {
      handleAgentCreateSubmit(form);
      return;
    }

    if (kind === 'startTransfer') {
      if (!isOrgOwner(S) || !isSubscriptionActive()) return;
      const email = String(form.elements.email?.value || '').trim().toLowerCase();
      if (!EMAIL_RE.test(email)) {
        setBanner('err', 'Enter a valid recipient email address.');
        renderOverlay();
        return;
      }
      runAction('startTransfer', async epoch => {
        const res = await invokeCall('transfer', { email });
        if (epoch !== sessionEpoch || !S) return;
        delete drafts.transferEmail;
        lastTransferOffer = {
          id: String(res?.id || ''),
          workspace: String(res?.workspace || wsDisplayName(currentWorkspace())),
          email,
          expires_at: res?.expires_at || ''
        };
        emitEvent('transfer.started', { email, workspace: lastTransferOffer.workspace });
        setBanner('ok', 'Ownership transfer requested for ' + email + '. They must accept within 7 days to complete.');
        loadTransfers(false);
      });
    }
  }

  function onPortalInput(e) {
    const el = e.target;
    const id = el.id;
    if (id === 'ctWsSearch') {
      overviewFilter.q = el.value;
      patchDynamicList('ctWsList', renderWorkspaceRows());
      return;
    }
    if (id === 'ctInboxSearch') {
      inbox.q = el.value;
      patchDynamicList('ctInboxList', renderInboxRows());
      return;
    }
    if (id === 'ctPlatformSearch') {
      platform.q = el.value;
      patchDynamicList('ctPlatformTable', renderPlatformTable());
      return;
    }
    if (id === 'ctMemberSearch') {
      memberFilter = el.value;
      patchDynamicList('ctMembersList', renderMemberRows());
      return;
    }
    if (id === 'ctCreateWsName') { drafts.createWsName = el.value; return; }
    if (id === 'ctSetupWsName') { drafts.setupWsName = el.value; return; }
    if (id === 'ctInviteEmail') { drafts.inviteEmail = el.value; return; }
    if (id === 'ctInviteName') { drafts.inviteName = el.value; return; }
    if (id === 'ctAgentName') { drafts.agentName = el.value; return; }
    if (id === 'ctSetupAgentName') { drafts.setupAgentName = el.value; return; }
    if (id === 'ctTransferEmail') { drafts.transferEmail = el.value; return; }
    if (id === 'ctBrandDisplayName') {
      drafts.brandDisplayName = el.value;
      updateBrandPreview();
      return;
    }
    if (id === 'ctBrandColorPicker') {
      drafts.brandColor = el.value;
      const textEl = document.getElementById('ctBrandColorText');
      if (textEl) textEl.value = el.value;
      updateBrandPreview();
      return;
    }
    if (id === 'ctBrandColorText') {
      drafts.brandColor = el.value;
      const valid = safeHex(el.value);
      const picker = document.getElementById('ctBrandColorPicker');
      if (valid && picker) picker.value = valid;
      updateBrandPreview();
    }
  }

  function onPortalChange(e) {
    const el = e.target;
    const id = el.id;
    if (id === 'ctWsSort') {
      overviewFilter.sort = el.value;
      renderOverlay();
      return;
    }
    if (id === 'ctInboxWorkspace') {
      inbox.workspace = el.value;
      renderOverlay();
      return;
    }
    if (id === 'ctInviteRole') {
      drafts.inviteRole = el.value;
      const hint = document.getElementById('ctInviteRoleHint');
      if (hint) {
        const info = ROLE_INFO[normRole(el.value)];
        hint.textContent = info ? info.summary : '';
      }
      return;
    }
    if (el.dataset?.ctRoleChange) {
      if (!isWorkspaceAdmin(S) || !isSubscriptionActive()) return;
      const email = String(el.dataset.ctRoleChange || '').trim().toLowerCase();
      const prevRole = normRole(el.dataset.ctPrevRole || '');
      const nextRole = normRole(el.value);
      if (!EMAIL_RE.test(email) || !INVITE_ROLES.includes(nextRole) || nextRole === prevRole) return;
      if (!isOrgOwner(S) && (nextRole === 'admin' || prevRole === 'admin')) {
        el.value = prevRole;
        setBanner('err', 'Only the workspace owner can manage Admin roles.');
        renderOverlay();
        return;
      }
      runAction('role:' + email, async epoch => {
        await invokeCall('invite', { email, role: nextRole });
        if (epoch !== sessionEpoch || !S) return;
        if (Array.isArray(S.members)) {
          S.members = S.members.map(m => (
            String(m.email || '').toLowerCase() === email ? { ...m, role: nextRole, enabled: true } : m
          ));
        }
        setBanner('ok', 'Updated ' + email + ' to ' + humanize(nextRole) + '.');
      });
      return;
    }
    if (id === 'ctPlatformPlan') {
      platform.plan = el.value;
      renderOverlay();
      return;
    }
    if (id === 'ctPlatformStatus') {
      platform.status = el.value;
      renderOverlay();
    }
  }

  function patchDynamicList(containerId, html) {
    const el = document.getElementById(containerId);
    if (!el) return;
    el.innerHTML = html;
    wireLogoFallbacks(el);
  }

  function updateBrandPreview() {
    const cur = currentWorkspace();
    const preview = document.getElementById('ctBrandPreview');
    if (!preview || !cur) return;
    const color = safeHex(drafts.brandColor ?? cur?.brand?.color) || DEFAULT_BRAND;
    const ink = contrastInk(color);
    const dn = String(drafts.brandDisplayName ?? cur?.brand?.display_name ?? '').trim();
    const label = dn || cur.name || 'Workspace';
    const mark = preview.querySelector('.ct-mark');
    if (mark) {
      mark.style.setProperty('--ct-brand', color);
      mark.style.setProperty('--ct-brand-ink', ink);
      if (!mark.querySelector('img')) mark.textContent = initials(label);
    }
    const title = preview.querySelector('strong');
    if (title) title.textContent = label;
    const code = preview.querySelector('.ct-mono');
    if (code) code.textContent = color;
  }

  // ---------- View Renderers ----------

  function filteredWorkspaces() {
    const q = overviewFilter.q.trim().toLowerCase();
    let list = workspaces().filter(w => {
      if (!w) return false;
      if (overviewFilter.kind !== 'all' && normRole(w.kind) !== overviewFilter.kind) return false;
      if (overviewFilter.attention === 'pending' && !(Number(w.pending) > 0 || Number(w.replies) > 0)) return false;
      if (q) {
        const hay = [w.name, w.brand?.display_name, w.organization, w.kind, w.role].join(' ').toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    const sort = overviewFilter.sort;
    list = [...list].sort((a, b) => {
      if (sort === 'pending') return (Number(b.pending) || 0) - (Number(a.pending) || 0) || wsDisplayName(a).localeCompare(wsDisplayName(b));
      if (sort === 'replies') return (Number(b.replies) || 0) - (Number(a.replies) || 0) || wsDisplayName(a).localeCompare(wsDisplayName(b));
      if (sort === 'contacts') return (Number(b.contacts) || 0) - (Number(a.contacts) || 0) || wsDisplayName(a).localeCompare(wsDisplayName(b));
      if (sort === 'name') return wsDisplayName(a).localeCompare(wsDisplayName(b));
      const aCur = a.id === S?.current ? 0 : 1;
      const bCur = b.id === S?.current ? 0 : 1;
      if (aCur !== bCur) return aCur - bCur;
      return (Number(b.pending) || 0) - (Number(a.pending) || 0) || wsDisplayName(a).localeCompare(wsDisplayName(b));
    });
    return list;
  }

  function renderWorkspaceRows() {
    const list = filteredWorkspaces();
    if (!list.length) {
      return '<div class="ct-empty"><strong>No matching workspaces</strong>Try clearing your search or filter.</div>';
    }
    return list.map(w => {
      const current = w.id === S?.current;
      const dn = wsDisplayName(w);
      const showOrig = w.brand?.display_name && w.brand.display_name.trim() && w.brand.display_name.trim() !== w.name;
      const pending = Number(w.pending) || 0;
      const replies = Number(w.replies) || 0;
      const contacts = Number(w.contacts) || 0;
      const campaigns = Number(w.campaigns) || 0;
      const isSwitching = switchingId === w.id;
      const role = normRole(w.role);
      const kind = normRole(w.kind);

      return '<div class="ct-ws-row ' + (current ? 'is-current' : '') + '">' +
        renderMark(w, 'lg') +
        '<div class="ct-ws-main">' +
          '<div class="ct-ws-title">' +
            '<strong>' + esc(dn) + '</strong>' +
            (current ? '<span class="ct-chip good">Current</span>' : '') +
            (kind ? '<span class="ct-chip">' + esc(humanize(kind)) + '</span>' : '') +
            (role ? '<span class="ct-chip">' + esc(humanize(role)) + '</span>' : '') +
          '</div>' +
          '<div class="ct-ws-sub">' +
            (w.organization ? '<span>' + esc(w.organization) + '</span>' : '') +
            (showOrig ? '<span>· ' + esc(w.name) + '</span>' : '') +
          '</div>' +
        '</div>' +
        '<div class="ct-ws-stats" aria-label="Workspace metrics">' +
          '<div class="ct-stat"><strong>' + esc(fmtNum(contacts)) + '</strong><small>Contacts</small></div>' +
          '<div class="ct-stat"><strong>' + esc(fmtNum(campaigns)) + '</strong><small>Campaigns</small></div>' +
          '<div class="ct-stat ' + (pending > 0 ? 'has-pending' : '') + '"><strong>' + esc(fmtNum(pending)) + '</strong><small>Pending</small></div>' +
          '<div class="ct-stat"><strong>' + esc(fmtNum(replies)) + '</strong><small>Replies</small></div>' +
        '</div>' +
        '<div>' +
          (current
            ? '<button type="button" class="ct-btn sm" data-ct-action="close">Active</button>'
            : '<button type="button" class="ct-btn sm pri" data-ct-action="switchWs" data-ct-id="' + esc(w.id) + '" ' + (switchingId ? 'disabled' : '') + '>' +
                (isSwitching ? 'Switching…' : 'Switch') +
              '</button>') +
        '</div>' +
      '</div>';
    }).join('');
  }

  function renderOverview() {
    const all = workspaces();
    const totals = all.reduce((acc, w) => {
      acc.contacts += Number(w?.contacts) || 0;
      acc.campaigns += Number(w?.campaigns) || 0;
      acc.pending += Number(w?.pending) || 0;
      acc.replies += Number(w?.replies) || 0;
      return acc;
    }, { contacts: 0, campaigns: 0, pending: 0, replies: 0 });
    const kinds = [...new Set(all.map(w => normRole(w?.kind)).filter(Boolean))];
    const owner = isOrgOwner(S) && S.organization?.kind === 'agency';
    const active = isSubscriptionActive();
    const limitWs = Number(S?.limits?.workspaces);
    const wsUsed = Number(S?.usage?.workspaces ?? orgWorkspaces().length);
    const atWsLimit = Number.isFinite(limitWs) && limitWs > 0 && wsUsed >= limitWs;

    const kpis =
      '<div class="ct-kpis">' +
        '<div class="ct-kpi"><small>Workspaces</small><strong>' + esc(fmtNum(all.length)) + '</strong>' +
          (limitWs > 0 ? '<span class="ct-kpi-sub">of ' + esc(fmtNum(limitWs)) + ' plan limit</span>' : '<span class="ct-kpi-sub">' + esc(humanize(S?.organization?.kind || 'workspace')) + '</span>') +
        '</div>' +
        '<div class="ct-kpi"><small>Contacts</small><strong>' + esc(fmtNum(totals.contacts)) + '</strong><span class="ct-kpi-sub">Across accessible workspaces</span></div>' +
        '<div class="ct-kpi"><small>Campaigns</small><strong>' + esc(fmtNum(totals.campaigns)) + '</strong><span class="ct-kpi-sub">Active &amp; draft</span></div>' +
        '<div class="ct-kpi"><small>Pending · Replies</small><strong>' + esc(fmtNum(totals.pending)) + '</strong><span class="ct-kpi-sub">' + esc(fmtNum(totals.replies)) + ' replies</span></div>' +
      '</div>';

    const inactiveBanner = !active
      ? '<div class="ct-banner err" role="alert">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Subscription inactive.</strong> Creating workspaces and editing records are paused; reading records and safety revocations stay open.</span>' +
          '</div>' +
          (isOrgOwner(S) ? '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="billing">Plan &amp; Billing</button>' : '') +
        '</div>'
      : '';

    const ob = computeOnboardingState();
    const setupCallout = isWorkspaceAdmin(S) && active && ob.completedCount < ob.totalCount && !setupDismissed
      ? '<div class="ct-setup-callout" role="region" aria-label="First workspace checklist">' +
          '<div class="ct-setup-callout-copy">' +
            '<span class="ct-setup-callout-icon" aria-hidden="true">' + icon('compass') + '</span>' +
            '<div>' +
              '<strong>' + esc(ob.kind === 'agency' ? 'Agency first workspace guide' : 'First workspace guide') + ' · ' + esc(ob.completedCount + ' of ' + ob.totalCount + ' ready') + '</strong>' +
              '<small>' + esc('Connect an external MCP agent, import fictional sample contacts, and walk through approving your first simulation.') + '</small>' +
            '</div>' +
          '</div>' +
          '<div class="ct-row-actions">' +
            '<button type="button" class="ct-btn sm pri" data-ct-action="openSetup">Open guide</button>' +
            '<button type="button" class="ct-btn sm ghost" data-ct-action="dismissSetup" aria-label="Dismiss guide">Dismiss</button>' +
          '</div>' +
        '</div>'
      : '';

    const transferCallout = transfers.items.length
      ? '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('swap') + '<span><strong>' + esc(transfers.items.length) + ' ownership transfer' + (transfers.items.length === 1 ? '' : 's') + ' awaiting action.</strong> Review and accept in Team &amp; Access.</span></div>' +
          '<button type="button" class="ct-btn sm" data-ct-action="openTransfers">Review transfers</button>' +
        '</div>'
      : '';

    const createdBanner = createdWs
      ? '<div class="ct-banner" role="status">' +
          '<div class="ct-banner-main">' + icon('check') + '<span>Workspace <strong>' + esc(createdWs.name) + '</strong> is ready.</span></div>' +
          '<button type="button" class="ct-btn sm pri" data-ct-action="switchWs" data-ct-id="' + esc(createdWs.id) + '" ' + (switchingId ? 'disabled' : '') + '>Open workspace</button>' +
        '</div>'
      : '';

    const toolbar =
      '<div class="ct-toolbar">' +
        '<div class="ct-finder">' + icon('search') +
          '<input id="ctWsSearch" class="ct-input" type="search" placeholder="Filter workspaces or organizations…" value="' + esc(overviewFilter.q) + '" aria-label="Filter workspaces">' +
        '</div>' +
        '<select id="ctWsSort" class="ct-select" aria-label="Sort workspaces">' +
          '<option value="default"' + (overviewFilter.sort === 'default' ? ' selected' : '') + '>Sort: Current &amp; pending</option>' +
          '<option value="pending"' + (overviewFilter.sort === 'pending' ? ' selected' : '') + '>Sort: Most pending</option>' +
          '<option value="replies"' + (overviewFilter.sort === 'replies' ? ' selected' : '') + '>Sort: Most replies</option>' +
          '<option value="contacts"' + (overviewFilter.sort === 'contacts' ? ' selected' : '') + '>Sort: Most contacts</option>' +
          '<option value="name"' + (overviewFilter.sort === 'name' ? ' selected' : '') + '>Sort: Name A–Z</option>' +
        '</select>' +
        (owner
          ? '<button type="button" class="ct-btn pri" data-ct-action="toggleCreateWs" ' + ((!active || atWsLimit) ? 'disabled title="' + esc(!active ? 'Subscription inactive' : 'Workspace limit reached') + '"' : '') + '>' + icon('plus') + (showCreateWs ? 'Cancel' : 'New workspace') + '</button>'
          : '') +
      '</div>';

    const limitNotice = owner && atWsLimit && active
      ? '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Workspace limit reached (' + esc(fmtNum(wsUsed) + ' / ' + fmtNum(limitWs)) + ').</strong> Upgrade to an Agency plan or review limits in Plan &amp; Billing to add more client workspaces.</span>' +
          '</div>' +
          '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="billing">Review plan</button>' +
        '</div>'
      : '';

    const pills =
      '<div class="ct-pills" role="group" aria-label="Workspace filters">' +
        '<button type="button" class="ct-pill" data-ct-action="filterAttention" data-ct-val="all" aria-pressed="' + (overviewFilter.attention === 'all') + '">All (' + esc(all.length) + ')</button>' +
        '<button type="button" class="ct-pill" data-ct-action="filterAttention" data-ct-val="pending" aria-pressed="' + (overviewFilter.attention === 'pending') + '">Needs attention</button>' +
        (kinds.length > 1
          ? '<button type="button" class="ct-pill" data-ct-action="filterKind" data-ct-val="all" aria-pressed="' + (overviewFilter.kind === 'all') + '">All types</button>' +
            kinds.map(k => '<button type="button" class="ct-pill" data-ct-action="filterKind" data-ct-val="' + esc(k) + '" aria-pressed="' + (overviewFilter.kind === k) + '">' + esc(humanize(k)) + '</button>').join('')
          : '') +
      '</div>';

    const createBox = owner && showCreateWs && active && !atWsLimit
      ? '<form class="ct-inline-box" data-ct-form="createWorkspace">' +
          '<div class="ct-form-row">' +
            '<label class="ct-field">New workspace name' +
              '<input id="ctCreateWsName" class="ct-input" name="name" type="text" maxlength="96" required placeholder="e.g. Northwind Advisory" value="' + esc(drafts.createWsName || '') + '">' +
            '</label>' +
            '<button type="submit" class="ct-btn pri" ' + (busyAction ? 'disabled' : '') + '>' + (busyAction === 'createWorkspace' ? 'Creating…' : 'Create workspace') + '</button>' +
          '</div>' +
        '</form>'
      : '';

    return kpis + inactiveBanner + setupCallout + transferCallout + createdBanner + limitNotice + toolbar + pills + createBox +
      '<div class="ct-card" id="ctWsList">' + renderWorkspaceRows() + '</div>';
  }

  // ---------- Guided First Workspace Tab (#ctTab-setup) ----------

  function renderSetup() {
    const cur = currentWorkspace();
    const ob = computeOnboardingState();
    const isAgency = ob.kind === 'agency';
    const owner = isOrgOwner(S);
    const active = isSubscriptionActive();
    const mcpUrl = resolveMcpUrl();
    const pct = ob.totalCount > 0 ? Math.round((ob.completedCount / ob.totalCount) * 100) : 0;
    const quota = usageQuotaSummary();
    const wsQuota = quota.rows.find(r => r.key === 'workspaces');
    const contactQuota = quota.rows.find(r => r.key === 'contacts');
    const sim = hostHooks.simulation || {};
    const liveExternal = Boolean(sim.external_delivery);
    const canSampleDirect = typeof hostHooks.runCommand === 'function' && active && !contactQuota?.atLimit;

    const hero =
      '<section class="ct-setup-hero" aria-label="First workspace progress">' +
        '<div class="ct-setup-hero-top">' +
          '<div>' +
            '<div class="ct-setup-eyebrow">' +
              '<span class="ct-chip">' + esc(isAgency ? 'Agency workspace path' : 'Direct workspace path') + '</span>' +
              '<span class="ct-chip ' + (liveExternal ? 'warn' : 'good') + '"><span class="ct-status-dot"></span>' +
                esc(liveExternal ? 'Restricted live delivery configured' : 'Simulation only · Real outreach off') +
              '</span>' +
            '</div>' +
            '<h3>' + esc('Welcome to ' + (cur ? wsDisplayName(cur) : 'Harksome')) + '</h3>' +
            '<p>' + esc(isAgency
              ? 'Isolate each client in its own workspace, connect an external MCP agent with least-privilege scopes, load fictional sample contacts, and verify simulation approval before inviting client stakeholders.'
              : 'Harksome hosts no models. Connect your external MCP agent, load fictional sample contacts using safe existing tools, and rehearse approving your first simulation while real outreach stays off.') + '</p>' +
          '</div>' +
          '<div class="ct-setup-score" aria-label="Setup completion">' +
            '<strong>' + esc(ob.completedCount + ' / ' + ob.totalCount) + '</strong>' +
            '<small>steps ready</small>' +
          '</div>' +
        '</div>' +
        '<div class="ct-bar ct-setup-bar" role="progressbar" aria-label="First workspace setup progress" aria-valuenow="' + esc(ob.completedCount) + '" aria-valuemin="0" aria-valuemax="' + esc(ob.totalCount) + '">' +
          '<div class="ct-bar-fill" style="width:' + pct + '%"></div>' +
        '</div>' +
        '<div class="ct-setup-checklist">' +
          ob.steps.map((st, idx) =>
            '<span class="ct-setup-pill ' + (st.done ? 'is-done' : '') + '">' +
              (st.done ? icon('check') : '<span class="ct-step-num">' + (idx + 1) + '</span>') +
              '<span>' + esc(st.title) + '</span>' +
            '</span>'
          ).join('') +
        '</div>' +
      '</section>';

    const inactiveNotice = !active
      ? '<div class="ct-banner err" role="alert">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Subscription inactive.</strong> Provisioning new workspaces, agent credentials, or sample contacts requires an active trial or plan.</span>' +
          '</div>' +
          (owner ? '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="billing">Plan &amp; Billing</button>' : '') +
        '</div>'
      : '';

    let stepNum = 0;

    // Optional Agency Step 1: Create first client workspace
    let agencyStep = '';
    if (isAgency) {
      stepNum += 1;
      const done = ob.steps.find(s => s.id === 'agency_workspace')?.done;
      const wsForm = owner && active && !wsQuota?.atLimit
        ? '<form class="ct-setup-inline-form" data-ct-form="setupCreateWorkspace">' +
            '<div class="ct-form-row">' +
              '<label class="ct-field">First client workspace name' +
                '<input id="ctSetupWsName" class="ct-input" name="name" type="text" maxlength="96" required placeholder="e.g. Juniper Works" value="' + esc(drafts.setupWsName || '') + '">' +
              '</label>' +
              '<button type="submit" class="ct-btn pri" ' + (busyAction ? 'disabled' : '') + '>' + icon('plus') + (busyAction === 'createWorkspace' ? 'Creating…' : 'Create client workspace') + '</button>' +
            '</div>' +
          '</form>'
        : (wsQuota?.atLimit
            ? '<div class="ct-note">Workspace limit reached (' + esc(fmtNum(wsQuota.used) + ' / ' + fmtNum(wsQuota.limit)) + '). Review plan options in Plan &amp; Billing.</div>'
            : '');

      agencyStep =
        '<article class="ct-card ct-step-card ' + (done ? 'is-done' : '') + '" data-ct-step="agency_workspace">' +
          '<div class="ct-card-head">' +
            '<div class="ct-step-head">' +
              '<span class="ct-step-badge ' + (done ? 'done' : '') + '">' + (done ? icon('check') : stepNum) + '</span>' +
              '<div>' +
                '<h3>Create an isolated client workspace</h3>' +
                '<p>Each client keeps separate contacts, campaigns, senders, agent permissions, and custom branding.</p>' +
              '</div>' +
            '</div>' +
            '<span class="ct-chip ' + (done ? 'good' : '') + '">' + (done ? 'Ready · ' + esc(orgWorkspaces().length) + ' workspaces' : 'Recommended first') + '</span>' +
          '</div>' +
          '<div class="ct-card-pad">' +
            wsForm +
            '<div class="ct-step-actions">' +
              '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="overview">Manage workspaces</button>' +
              '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="access">Customize workspace branding</button>' +
            '</div>' +
          '</div>' +
        '</article>';
    }

    // Step: Connect external MCP
    stepNum += 1;
    const mcpDone = ob.steps.find(s => s.id === 'connect_mcp')?.done;
    const activeSnippet =
      setupSnippetMode === 'oauth' ? buildOAuthDiscoverySnippet()
      : setupSnippetMode === 'verify' ? buildVerifySnippet()
      : buildMcpConfigSnippet();
    const activeSnippetLabel =
      setupSnippetMode === 'oauth' ? 'OAuth discovery details'
      : setupSnippetMode === 'verify' ? 'MCP verification calls'
      : 'MCP JSON config';

    const secretReveal = revealedAgent
      ? '<div class="ct-secret" role="region" aria-label="One-time agent token">' +
          '<div class="ct-secret-head">' +
            '<strong>' + icon('key') + ' ' + esc(revealedAgent.name) + '</strong>' +
            '<span class="ct-chip warn">One-time secret · Shown once</span>' +
          '</div>' +
          '<p class="ct-secret-warn">Copy this token or the MCP config snippet below now. Harksome wipes it from memory when dismissed or closed.</p>' +
          '<div class="ct-secret-code">' +
            '<code>' + esc(revealedAgent.token) + '</code>' +
            '<button type="button" class="ct-btn sm pri" data-ct-action="copyAgentToken">' + icon('copy') + 'Copy token</button>' +
          '</div>' +
          '<div class="ct-secret-foot">' +
            (revealedAgent.id ? '<span class="ct-mono ct-dim-text">Agent ID: ' + esc(revealedAgent.id) + '</span>' : '<span></span>') +
            '<button type="button" class="ct-btn sm" data-ct-action="dismissAgentToken">Done, hide token</button>' +
          '</div>' +
        '</div>'
      : '';

    const mcpStep =
      '<article class="ct-card ct-step-card ' + (mcpDone ? 'is-done' : '') + '" data-ct-step="connect_mcp">' +
        '<div class="ct-card-head">' +
          '<div class="ct-step-head">' +
            '<span class="ct-step-badge ' + (mcpDone ? 'done' : '') + '">' + (mcpDone ? icon('check') : stepNum) + '</span>' +
            '<div>' +
              '<h3>Connect your external MCP agent</h3>' +
              '<p>Streamable HTTP over <span class="ct-mono">' + esc(mcpUrl) + '</span>. New agents start read-only with messaging blocked.</p>' +
            '</div>' +
          '</div>' +
          '<span class="ct-chip ' + (mcpDone ? 'good' : 'warn') + '">' + (mcpDone ? 'Agent provisioned' : 'Step ' + stepNum) + '</span>' +
        '</div>' +
        '<div class="ct-card-pad">' +
          '<div class="ct-kv-row">' +
            '<div class="ct-kv">' +
              '<small>MCP endpoint</small>' +
              '<code class="ct-mono">' + esc(mcpUrl) + '</code>' +
              '<button type="button" class="ct-btn sm ghost" data-ct-action="copySetupSnippet" data-ct-kind="mcpUrl" data-ct-label="MCP endpoint URL">' + icon('copy') + 'Copy</button>' +
            '</div>' +
            '<div class="ct-kv">' +
              '<small>Workspace ID (pass on every tool call)</small>' +
              '<code class="ct-mono">' + esc(cur?.id || '—') + '</code>' +
              '<button type="button" class="ct-btn sm ghost" data-ct-action="copySetupSnippet" data-ct-kind="workspaceId" data-ct-label="Workspace ID">' + icon('copy') + 'Copy</button>' +
            '</div>' +
          '</div>' +
          (active
            ? '<form class="ct-setup-inline-form" data-ct-form="setupCreateAgent">' +
                '<div class="ct-form-row">' +
                  '<label class="ct-field">Create a scoped agent token' +
                    '<input id="ctSetupAgentName" class="ct-input" name="name" type="text" maxlength="120" required placeholder="' + esc(isAgency ? 'e.g. Agency Research Agent' : 'e.g. Sales Copilot') + '" value="' + esc(drafts.setupAgentName || '') + '">' +
                  '</label>' +
                  '<button type="submit" class="ct-btn pri" ' + (busyAction ? 'disabled' : '') + '>' + icon('key') + (busyAction === 'createAgent' ? 'Creating…' : 'Create agent token') + '</button>' +
                '</div>' +
              '</form>'
            : '') +
          secretReveal +
          '<div class="ct-snippet-box">' +
            '<div class="ct-snippet-bar">' +
              '<div class="ct-pills ct-pills-tight" role="group" aria-label="MCP connection snippet format">' +
                '<button type="button" class="ct-pill" data-ct-action="setupSnippetMode" data-ct-val="mcp" aria-pressed="' + (setupSnippetMode === 'mcp') + '">Bearer token JSON</button>' +
                '<button type="button" class="ct-pill" data-ct-action="setupSnippetMode" data-ct-val="oauth" aria-pressed="' + (setupSnippetMode === 'oauth') + '">OAuth 2.1 discovery</button>' +
                '<button type="button" class="ct-pill" data-ct-action="setupSnippetMode" data-ct-val="verify" aria-pressed="' + (setupSnippetMode === 'verify') + '">First MCP calls</button>' +
              '</div>' +
              '<button type="button" class="ct-btn sm" data-ct-action="copySetupSnippet" data-ct-kind="' + esc(setupSnippetMode) + '" data-ct-label="' + esc(activeSnippetLabel) + '">' + icon('copy') + 'Copy</button>' +
            '</div>' +
            '<pre class="ct-code-block"><code>' + esc(activeSnippet) + '</code></pre>' +
          '</div>' +
          (isAgency
            ? '<div class="ct-note ct-mt-10"><strong>Agency multi-client tip:</strong> Keep one home agent and link it to selected client workspaces under <strong>Settings → Agent workspaces</strong>. Linked actors start read-only in each client workspace and never share permissions across clients.</div>'
            : '') +
          '<div class="ct-step-actions">' +
            '<button type="button" class="ct-btn sm" data-ct-action="openMandates">' + icon('shield') + 'Configure agent permissions</button>' +
            '<button type="button" class="ct-btn sm ghost" data-ct-action="openTab" data-ct-target="access">Team &amp; Access</button>' +
          '</div>' +
        '</div>' +
      '</article>';

    // Step: Import or sample contacts via safe existing tools
    stepNum += 1;
    const importDone = ob.steps.find(s => s.id === 'import_contacts')?.done;
    const samplePayload = buildSampleBulkPayload();
    const importStep =
      '<article class="ct-card ct-step-card ' + (importDone ? 'is-done' : '') + '" data-ct-step="import_contacts">' +
        '<div class="ct-card-head">' +
          '<div class="ct-step-head">' +
            '<span class="ct-step-badge ' + (importDone ? 'done' : '') + '">' + (importDone ? icon('check') : stepNum) + '</span>' +
            '<div>' +
              '<h3>Import or sample contacts via safe existing tools</h3>' +
              '<p>Use fictional fixtures or bounded MCP upserts (<span class="ct-mono">contact_bulk_upsert</span>). Opt-outs and verified emails are never overwritten.</p>' +
            '</div>' +
          '</div>' +
          '<span class="ct-chip ' + (importDone ? 'good' : '') + '">' + esc(fmtNum(cur?.contacts || 0)) + ' contacts</span>' +
        '</div>' +
        '<div class="ct-card-pad">' +
          '<div class="ct-sample-grid">' +
            FICTIONAL_SAMPLE_CONTACTS.map(c =>
              '<div class="ct-sample-item">' +
                '<strong>' + esc(c.name) + '</strong>' +
                '<small>' + esc(c.company) + ' · <span class="ct-mono">' + esc(c.email) + '</span></small>' +
              '</div>'
            ).join('') +
          '</div>' +
          '<div class="ct-step-actions">' +
            (canSampleDirect
              ? '<button type="button" class="ct-btn sm pri" data-ct-action="runSampleImport" ' + (busyAction ? 'disabled' : '') + '>' +
                  icon('plus') + (busyAction === 'runSampleImport' ? 'Adding sample contacts…' : 'Load 3 fictional sample contacts') +
                '</button>'
              : '') +
            '<button type="button" class="ct-btn sm ' + (canSampleDirect ? '' : 'pri') + '" data-ct-action="copySetupSnippet" data-ct-kind="sample" data-ct-label="contact_bulk_upsert sample payload">' + icon('copy') + 'Copy contact_bulk_upsert payload</button>' +
            '<button type="button" class="ct-btn sm" data-ct-action="goHostScreen" data-ct-screen="People">' + icon('users') + 'Open People screen</button>' +
          '</div>' +
          '<details class="ct-details ct-mt-10">' +
            '<summary>Preview safe <span class="ct-mono">contact_bulk_upsert</span> JSON payload &amp; hygiene tools</summary>' +
            '<pre class="ct-code-block"><code>' + esc(samplePayload) + '</code></pre>' +
            '<p class="ct-detail-note">After importing, run <span class="ct-mono">reachability_report</span> to separate missing emails from opt-outs, and <span class="ct-mono">contact_duplicates</span> / <span class="ct-mono">contact_merge</span> (previewable and reversible) for data hygiene. Use <span class="ct-mono">company_bulk_upsert</span> for company batches.</p>' +
          '</details>' +
        '</div>' +
      '</article>';

    // Step: Preview & approve first simulation
    stepNum += 1;
    const simDone = ob.steps.find(s => s.id === 'approve_simulation')?.done;
    const simPrompt = buildSimulationPrompt();
    const simStep =
      '<article class="ct-card ct-step-card ' + (simDone ? 'is-done' : '') + '" data-ct-step="approve_simulation">' +
        '<div class="ct-card-head">' +
          '<div class="ct-step-head">' +
            '<span class="ct-step-badge ' + (simDone ? 'done' : '') + '">' + (simDone ? icon('check') : stepNum) + '</span>' +
            '<div>' +
              '<h3>Walk through approving your first simulation</h3>' +
              '<p>Rehearse the full review loop end-to-end with zero external sends. Real outreach stays off by default.</p>' +
            '</div>' +
          '</div>' +
          '<span class="ct-chip ' + (simDone ? 'good' : 'warn') + '">' +
            (Number(cur?.pending || 0) > 0 ? esc(cur.pending + ' awaiting review') : (simDone ? 'Rehearsed' : 'Simulation safe')) +
          '</span>' +
        '</div>' +
        '<div class="ct-card-pad">' +
          '<ol class="ct-sim-steps">' +
            '<li><strong>Keep the agent in Review mode:</strong> In <em>Settings → Connected agents</em>, enable record writes when ready and select <strong>Review</strong> so every message waits for explicit owner approval.</li>' +
            '<li><strong>Dry-run &amp; submit via MCP:</strong> Your connected agent checks <span class="ct-mono">sender_list</span>, creates an audience &amp; campaign (<span class="ct-mono">audience_save</span>, <span class="ct-mono">campaign_save</span>), validates with <span class="ct-mono">plan_preview</span> (rolls back without saving), then submits <span class="ct-mono">plan_save</span> or <span class="ct-mono">message_send</span>.</li>' +
            '<li><strong>Inspect &amp; approve in Inbox:</strong> Open <em>Inbox → Needs review</em>, review the contact context and exact copy, and choose <strong>Approve simulation</strong>, <strong>Request revision</strong>, or <strong>Decline</strong>.</li>' +
            '<li><strong>Verify delivery &amp; stop-on-reply:</strong> Check <em>Activity</em> (or MCP <span class="ct-mono">delivery_history</span> with <span class="ct-mono">include_simulated: true</span>), and optionally record a simulated reply (<span class="ct-mono">inbound_record</span>) to watch follow-ups halt automatically.</li>' +
          '</ol>' +
          '<div class="ct-step-actions">' +
            '<button type="button" class="ct-btn sm pri" data-ct-action="goHostScreen" data-ct-screen="Inbox">' + icon('inbox') + 'Open Inbox' + (Number(cur?.pending || 0) > 0 ? ' (' + esc(cur.pending) + ')' : '') + '</button>' +
            '<button type="button" class="ct-btn sm" data-ct-action="copySetupSnippet" data-ct-kind="simPrompt" data-ct-label="Simulation walkthrough prompt">' + icon('copy') + 'Copy agent prompt</button>' +
            '<button type="button" class="ct-btn sm" data-ct-action="goHostScreen" data-ct-screen="Settings">' + icon('shield') + 'Connected agents</button>' +
          '</div>' +
          '<details class="ct-details ct-mt-10">' +
            '<summary>View simulation walkthrough prompt for your MCP client</summary>' +
            '<pre class="ct-code-block"><code>' + esc(simPrompt) + '</code></pre>' +
          '</details>' +
        '</div>' +
      '</article>';

    const handoffFoot =
      '<div class="ct-note ct-mt-14 ct-setup-foot">' +
        '<span>' + esc(isAgency
          ? 'Ready to bring in your client? Invite them as Approver or Viewer — or Admin when preparing a two-party ownership handoff.'
          : 'Working with teammates? Invite operators, approvers, or viewers in Team & Access with least-privilege roles.') + '</span>' +
        '<div class="ct-row-actions">' +
          '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="access">' + icon('users') + 'Invite team' + (isAgency ? ' &amp; handoffs' : '') + '</button>' +
          (owner ? '<button type="button" class="ct-btn sm ghost" data-ct-action="openTab" data-ct-target="billing">' + icon('card') + 'Plan &amp; limits</button>' : '') +
        '</div>' +
      '</div>';

    return hero + inactiveNotice + agencyStep + mcpStep + importStep + simStep + handoffFoot;
  }

  function renderInboxRows() {
    if (inbox.loading && !inbox.loaded) {
      return '<div class="ct-empty">Loading unified inbox…</div>';
    }
    if (inbox.error) {
      return '<div class="ct-empty"><strong>Could not load unified inbox</strong>' + esc(inbox.error) +
        '<div class="ct-empty-action"><button type="button" class="ct-btn sm" data-ct-action="inboxRefresh">Try again</button></div></div>';
    }
    const q = inbox.q.trim().toLowerCase();
    const wsMap = new Map(workspaces().map(w => [w.id, w]));
    const items = inbox.items.filter(item => {
      if (!item) return false;
      if (inbox.workspace !== 'all' && item.workspace_id !== inbox.workspace) return false;
      if (inbox.kind !== 'all' && normRole(item.kind) !== inbox.kind) return false;
      if (q) {
        const hay = [item.title, item.workspace, item.kind].join(' ').toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    if (!items.length) {
      return '<div class="ct-empty"><strong>' + (inbox.items.length ? 'No matching items' : 'All caught up') + '</strong>' +
        (inbox.items.length ? 'Adjust your search or filters.' : 'No unified inbox items across your workspaces right now.') + '</div>';
    }

    return items.map(item => {
      const ws = wsMap.get(item.workspace_id);
      const color = ws ? wsBrandColor(ws) : DEFAULT_BRAND;
      const wsLabel = item.workspace || (ws ? wsDisplayName(ws) : 'Workspace');
      const kind = normRole(item.kind);
      const kindCls = kind === 'reply' ? 'good' : (kind === 'approval' || kind === 'pending' ? 'warn' : '');
      const absTime = item.at ? new Date(item.at).toLocaleString() : '';

      return '<button type="button" class="ct-inbox-row" data-ct-action="switchWs" data-ct-id="' + esc(item.workspace_id) + '" ' + (switchingId ? 'disabled' : '') + '>' +
        '<span class="ct-dot" style="--ct-brand:' + color + '" aria-hidden="true"></span>' +
        '<span class="ct-inbox-main">' +
          '<strong>' + esc(item.title || 'Untitled item') + '</strong>' +
          '<span class="ct-inbox-meta">' +
            '<span>' + esc(wsLabel) + '</span>' +
            (kind ? '<span class="ct-chip ' + kindCls + '">' + esc(humanize(kind)) + '</span>' : '') +
            (item.workspace_id === S?.current ? '<span class="ct-chip good">Current</span>' : '') +
          '</span>' +
        '</span>' +
        '<span class="ct-time" title="' + esc(absTime) + '">' + esc(fmtRelative(item.at)) + '</span>' +
        icon('right') +
      '</button>';
    }).join('');
  }

  function renderInbox() {
    const wsOptions = new Map();
    workspaces().forEach(w => { if (w?.id) wsOptions.set(w.id, wsDisplayName(w)); });
    inbox.items.forEach(item => {
      if (item?.workspace_id && !wsOptions.has(item.workspace_id)) {
        wsOptions.set(item.workspace_id, item.workspace || item.workspace_id);
      }
    });
    const kinds = [...new Set(inbox.items.map(i => normRole(i?.kind)).filter(Boolean))];

    const toolbar =
      '<div class="ct-toolbar">' +
        '<div class="ct-finder">' + icon('search') +
          '<input id="ctInboxSearch" class="ct-input" type="search" placeholder="Search inbox across workspaces…" value="' + esc(inbox.q) + '" aria-label="Search unified inbox">' +
        '</div>' +
        '<select id="ctInboxWorkspace" class="ct-select" aria-label="Filter by workspace">' +
          '<option value="all"' + (inbox.workspace === 'all' ? ' selected' : '') + '>All workspaces</option>' +
          [...wsOptions.entries()].map(([id, label]) =>
            '<option value="' + esc(id) + '"' + (inbox.workspace === id ? ' selected' : '') + '>' + esc(label) + '</option>'
          ).join('') +
        '</select>' +
        '<button type="button" class="ct-btn" data-ct-action="inboxRefresh" ' + (inbox.loading ? 'disabled' : '') + '>' +
          icon('refresh') + (inbox.loading ? 'Refreshing…' : 'Refresh') +
        '</button>' +
      '</div>';

    const pills = kinds.length > 0
      ? '<div class="ct-pills" role="group" aria-label="Filter inbox by kind">' +
          '<button type="button" class="ct-pill" data-ct-action="inboxKind" data-ct-val="all" aria-pressed="' + (inbox.kind === 'all') + '">All (' + esc(inbox.items.length) + ')</button>' +
          kinds.map(k => '<button type="button" class="ct-pill" data-ct-action="inboxKind" data-ct-val="' + esc(k) + '" aria-pressed="' + (inbox.kind === k) + '">' + esc(humanize(k)) + '</button>').join('') +
        '</div>'
      : '';

    return toolbar + pills + '<div class="ct-card" id="ctInboxList">' + renderInboxRows() + '</div>';
  }

  // ---------- Team, Access, Branding, Agents & Ownership Handoffs (#ctTab-access) ----------

  function renderMemberRows() {
    const admin = isWorkspaceAdmin(S);
    const owner = isOrgOwner(S);
    const active = isSubscriptionActive();
    const members = membersList();
    const q = memberFilter.trim().toLowerCase();
    const filtered = q
      ? members.filter(m => [m?.email, m?.role].join(' ').toLowerCase().includes(q))
      : members;

    if (!filtered.length) {
      return '<div class="ct-empty">' + (members.length ? 'No matching workspace members.' : 'No workspace members listed.') + '</div>';
    }

    const allowedRoleChanges = owner ? INVITE_ROLES : INVITE_ROLES.filter(r => r !== 'admin');

    return filtered.map(m => {
      const email = String(m?.email || '');
      const emailLower = email.toLowerCase();
      const role = normRole(m?.role);
      const enabled = m?.enabled !== false;
      const isSelf = S?.email && emailLower === String(S.email).toLowerCase();
      const canManageTarget = admin && role !== 'owner' && !isSelf && (owner || role !== 'admin');
      const canRevoke = canManageTarget && enabled;
      const canReinvite = canManageTarget && !enabled && active;
      const canChangeRole = canManageTarget && enabled && active;
      const isConfirmingRevoke = confirmRevokeEmail === emailLower;
      const revoking = busyAction === 'revoke:' + emailLower;
      const reinviting = busyAction === 'reinvite:' + emailLower;
      const changingRole = busyAction === 'role:' + emailLower;
      const roleDesc = ROLE_INFO[role]?.summary || '';

      return '<div class="ct-row ' + (enabled ? '' : 'is-disabled') + '" data-ct-member="' + esc(emailLower) + '">' +
        '<div class="ct-row-info">' +
          '<strong>' + esc(email) + (isSelf ? ' <span class="ct-chip">You</span>' : '') + '</strong>' +
          '<small>' + esc(humanize(role)) + ' · ' + (enabled ? 'Active' : 'Revoked') + (roleDesc ? ' — ' + esc(roleDesc) : '') + '</small>' +
        '</div>' +
        '<div class="ct-row-actions">' +
          '<span class="ct-chip ' + (enabled ? 'good' : 'stop') + '"><span class="ct-status-dot"></span>' + (enabled ? 'Active' : 'Revoked') + '</span>' +
          (canChangeRole
            ? '<select class="ct-select ct-select-sm" aria-label="Change role for ' + esc(email) + '" data-ct-role-change="' + esc(email) + '" data-ct-prev-role="' + esc(role) + '" ' + (busyAction ? 'disabled' : '') + '>' +
                allowedRoleChanges.map(r => '<option value="' + r + '"' + (r === role ? ' selected' : '') + '>' + esc(humanize(r)) + '</option>').join('') +
              '</select>'
            : '') +
          (changingRole ? '<span class="ct-dim-text">Saving…</span>' : '') +
          (canReinvite
            ? '<button type="button" class="ct-btn sm" data-ct-action="reinviteMember" data-ct-email="' + esc(email) + '" data-ct-role="' + esc(role || 'operator') + '" ' + (busyAction ? 'disabled' : '') + '>' +
                (reinviting ? 'Re-inviting…' : 'Re-invite') +
              '</button>'
            : '') +
          (canRevoke && !isConfirmingRevoke
            ? '<button type="button" class="ct-btn sm danger" data-ct-action="startRevokeMember" data-ct-email="' + esc(email) + '" ' + (busyAction ? 'disabled' : '') + '>Revoke</button>'
            : '') +
        '</div>' +
        (isConfirmingRevoke
          ? '<div class="ct-confirm-strip" role="alert">' +
              '<span><strong>Revoke ' + esc(email) + '?</strong> Immediately disables workspace access and invalidates active sign-in sessions.</span>' +
              '<div class="ct-row-actions">' +
                '<button type="button" class="ct-btn sm" data-ct-action="cancelRevokeMember" ' + (busyAction ? 'disabled' : '') + '>Cancel</button>' +
                '<button type="button" class="ct-btn sm pri-danger" data-ct-action="revokeMember" data-ct-email="' + esc(email) + '" ' + (busyAction ? 'disabled' : '') + '>' +
                  (revoking ? 'Revoking…' : 'Confirm revoke') +
                '</button>' +
              '</div>' +
            '</div>'
          : '') +
      '</div>';
    }).join('');
  }

  function renderAccess() {
    const cur = currentWorkspace();
    const admin = isWorkspaceAdmin(S);
    const owner = isOrgOwner(S);
    const active = isSubscriptionActive();
    const members = membersList();
    const activeMembers = members.filter(m => m?.enabled !== false).length;
    const quota = usageQuotaSummary();
    const seatQuota = quota.rows.find(r => r.key === 'seats');
    const inviteableRoles = owner ? INVITE_ROLES : INVITE_ROLES.filter(r => r !== 'admin');
    const selectedInviteRole = inviteableRoles.includes(normRole(drafts.inviteRole)) ? normRole(drafts.inviteRole) : 'operator';

    const inactiveBanner = !active
      ? '<div class="ct-banner err" role="alert">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Subscription inactive.</strong> Inviting members, updating branding, creating agent tokens, and initiating transfers are paused. Revoking member access remains available as a safety control.</span>' +
          '</div>' +
          (owner ? '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="billing">Plan &amp; Billing</button>' : '') +
        '</div>'
      : '';

    const seatLimitBanner = admin && active && seatQuota?.atLimit
      ? '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Organization seat limit reached (' + esc(fmtNum(seatQuota.used) + ' / ' + fmtNum(seatQuota.limit)) + ').</strong> Upgrade your plan or revoke an unused seat before inviting a new person. Updating an existing member\'s role does not use an extra seat.</span>' +
          '</div>' +
          (owner ? '<button type="button" class="ct-btn sm" data-ct-action="openTab" data-ct-target="billing">Review plan</button>' : '') +
        '</div>'
      : '';

    const roleCompareBox = showRoleCompare
      ? '<div class="ct-role-matrix" role="region" aria-label="Workspace role permissions">' +
          INVITE_ROLES.map(r =>
            '<div class="ct-role-item">' +
              '<strong>' + esc(ROLE_INFO[r].label) + (ROLE_INFO[r].ownerOnly ? ' <span class="ct-chip">Owner invites only</span>' : '') + '</strong>' +
              '<small>' + esc(ROLE_INFO[r].summary) + '</small>' +
            '</div>'
          ).join('') +
        '</div>'
      : '';

    const inviteReceipt = lastInvited
      ? '<div class="ct-handoff-box ct-mt-10" role="status">' +
          '<div class="ct-handoff-head">' +
            '<strong>' + icon('check') + ' ' + esc(lastInvited.email) + ' · ' + esc(humanize(lastInvited.role)) + '</strong>' +
            '<button type="button" class="ct-iconbtn" data-ct-action="dismissLastInvited" aria-label="Dismiss invite summary">' + icon('close') + '</button>' +
          '</div>' +
          '<p>' + esc('When email sign-in is enabled, Harksome emails a single-use sign-in link (valid 15 minutes). Share the console URL below so they can open ' + (cur ? wsDisplayName(cur) : 'this workspace') + ' directly.') + '</p>' +
          '<div class="ct-row-actions">' +
            '<button type="button" class="ct-btn sm" data-ct-action="copySetupSnippet" data-ct-kind="signInUrl" data-ct-label="Harksome sign-in URL">' + icon('copy') + 'Copy sign-in URL</button>' +
          '</div>' +
        '</div>'
      : '';

    // 1. Members card
    const inviteForm = admin
      ? '<div class="ct-card-pad ct-divider">' +
          '<form data-ct-form="inviteMember">' +
            '<div class="ct-form-row">' +
              '<label class="ct-field">Invite member by email' +
                '<input id="ctInviteEmail" class="ct-input" name="email" type="email" maxlength="320" required placeholder="teammate@company.invalid" value="' + esc(drafts.inviteEmail || '') + '" ' + (!active ? 'disabled' : '') + '>' +
              '</label>' +
              '<label class="ct-field ct-field-name">Display name (optional)' +
                '<input id="ctInviteName" class="ct-input" name="name" type="text" maxlength="120" placeholder="e.g. Jordan Lee" value="' + esc(drafts.inviteName || '') + '" ' + (!active ? 'disabled' : '') + '>' +
              '</label>' +
              '<label class="ct-field ct-field-role">Role' +
                '<select id="ctInviteRole" class="ct-select" name="role" ' + (!active ? 'disabled' : '') + '>' +
                  inviteableRoles.map(r => '<option value="' + r + '"' + (selectedInviteRole === r ? ' selected' : '') + '>' + esc(humanize(r)) + '</option>').join('') +
                '</select>' +
              '</label>' +
              '<button type="submit" class="ct-btn pri" ' + ((busyAction || !active) ? 'disabled' : '') + '>' + (busyAction === 'inviteMember' ? 'Inviting…' : 'Invite') + '</button>' +
            '</div>' +
          '</form>' +
          '<div class="ct-role-hint-bar">' +
            '<span id="ctInviteRoleHint">' + esc(ROLE_INFO[selectedInviteRole]?.summary || '') + '</span>' +
            '<button type="button" class="ct-btn sm ghost" data-ct-action="toggleRoleCompare" aria-expanded="' + showRoleCompare + '">' + (showRoleCompare ? 'Hide roles' : 'Compare roles') + '</button>' +
          '</div>' +
          (!owner ? '<div class="ct-dim-note">Only the workspace owner can invite or promote Admins.</div>' : '') +
          roleCompareBox +
          inviteReceipt +
        '</div>'
      : '<div class="ct-card-pad ct-divider"><div class="ct-note">Owner or admin access is required to invite or revoke workspace members.</div></div>';

    const memberSearchBar = members.length >= 6
      ? '<div class="ct-card-pad ct-divider">' +
          '<div class="ct-finder">' + icon('search') +
            '<input id="ctMemberSearch" class="ct-input" type="search" placeholder="Filter workspace members…" value="' + esc(memberFilter) + '" aria-label="Filter workspace members">' +
          '</div>' +
        '</div>'
      : '';

    const seatPill = seatQuota?.hasLimit && owner
      ? '<span class="ct-chip ' + (seatQuota.atLimit ? 'stop' : (seatQuota.nearLimit ? 'warn' : '')) + '">' +
          esc(fmtNum(seatQuota.used) + ' / ' + fmtNum(seatQuota.limit) + ' org seats') +
        '</span>'
      : '';

    const membersCard =
      '<div class="ct-card">' +
        '<div class="ct-card-head">' +
          '<div><h3>Workspace members</h3><p>' + esc(activeMembers + ' active of ' + members.length + ' total in ' + (cur ? wsDisplayName(cur) : 'workspace')) + '</p></div>' +
          '<div class="ct-row-actions">' + seatPill + '<span class="ct-chip">' + esc(humanize(S?.role)) + '</span></div>' +
        '</div>' +
        inviteForm +
        memberSearchBar +
        '<div id="ctMembersList">' + renderMemberRows() + '</div>' +
      '</div>';

    // 2. Branding card (owner/admin editable)
    const brandColor = safeHex(drafts.brandColor ?? cur?.brand?.color) || DEFAULT_BRAND;
    const brandDisplay = drafts.brandDisplayName ?? cur?.brand?.display_name ?? '';
    const previewWs = cur ? { ...cur, brand: { ...(cur.brand || {}), color: brandColor, display_name: brandDisplay } } : null;

    const brandCard = admin
      ? '<div class="ct-card">' +
          '<div class="ct-card-head">' +
            '<div><h3>Workspace branding</h3><p>Customize the display name and accent swatch for this workspace.</p></div>' +
          '</div>' +
          '<div class="ct-card-pad">' +
            '<div class="ct-brand-preview" id="ctBrandPreview">' +
              renderMark(previewWs, 'lg') +
              '<div><strong>' + esc(String(brandDisplay).trim() || cur?.name || 'Workspace') + '</strong>' +
                '<div class="ct-mono ct-dim-text">' + esc(brandColor) + '</div></div>' +
            '</div>' +
            '<div class="ct-swatches" role="group" aria-label="Preset brand colors">' +
              BRAND_SWATCHES.map(([hex, label]) =>
                '<button type="button" class="ct-swatch" data-ct-action="pickSwatch" data-ct-hex="' + hex + '" aria-label="' + esc(label) + '" title="' + esc(label) + '" aria-pressed="' + (brandColor === hex) + '" style="background:' + hex + '" ' + (!active ? 'disabled' : '') + '></button>'
              ).join('') +
            '</div>' +
            '<form data-ct-form="saveBrand">' +
              '<div class="ct-form-row">' +
                '<label class="ct-field ct-field-color">Accent color' +
                  '<div class="ct-color-group">' +
                    '<input id="ctBrandColorPicker" class="ct-color-picker" type="color" value="' + esc(brandColor) + '" aria-label="Pick brand color" ' + (!active ? 'disabled' : '') + '>' +
                    '<input id="ctBrandColorText" class="ct-input ct-mono" name="color" type="text" maxlength="7" required value="' + esc(drafts.brandColor ?? brandColor) + '" placeholder="#b63310" ' + (!active ? 'disabled' : '') + '>' +
                  '</div>' +
                '</label>' +
                '<label class="ct-field">Display name' +
                  '<input id="ctBrandDisplayName" class="ct-input" name="display_name" type="text" maxlength="120" value="' + esc(brandDisplay) + '" placeholder="' + esc(cur?.name || 'Workspace display name') + '" ' + (!active ? 'disabled' : '') + '>' +
                '</label>' +
                '<button type="submit" class="ct-btn pri" ' + ((busyAction || !active) ? 'disabled' : '') + '>' + (busyAction === 'saveBrand' ? 'Saving…' : 'Save brand') + '</button>' +
              '</div>' +
            '</form>' +
          '</div>' +
        '</div>'
      : '';

    // 3. Agent credentials card (owner/admin only, one-time secret)
    const secretBox = revealedAgent
      ? '<div class="ct-secret" role="region" aria-label="One-time agent token">' +
          '<div class="ct-secret-head">' +
            '<strong>' + icon('key') + ' ' + esc(revealedAgent.name) + '</strong>' +
            '<span class="ct-chip warn">One-time secret</span>' +
          '</div>' +
          '<p class="ct-secret-warn">Copy this token now. Harksome does not persist or reveal it again once dismissed or closed.</p>' +
          '<div class="ct-secret-code">' +
            '<code>' + esc(revealedAgent.token) + '</code>' +
            '<button type="button" class="ct-btn sm pri" data-ct-action="copyAgentToken">' + icon('copy') + 'Copy token</button>' +
            '<button type="button" class="ct-btn sm" data-ct-action="copySetupSnippet" data-ct-kind="mcp" data-ct-label="MCP JSON config">' + icon('terminal') + 'Copy MCP JSON</button>' +
          '</div>' +
          '<div class="ct-secret-foot">' +
            (revealedAgent.id ? '<span class="ct-mono ct-dim-text">Agent ID: ' + esc(revealedAgent.id) + ' · Endpoint: ' + esc(resolveMcpUrl()) + '</span>' : '<span></span>') +
            '<div class="ct-row-actions">' +
              '<button type="button" class="ct-btn sm" data-ct-action="openMandates" data-ct-agent-id="' + esc(revealedAgent.id || '') + '">' + icon('shield') + 'Permissions</button>' +
              '<button type="button" class="ct-btn sm" data-ct-action="dismissAgentToken">Done, hide token</button>' +
            '</div>' +
          '</div>' +
        '</div>'
      : '';

    const agentCard = admin
      ? '<div class="ct-card">' +
          '<div class="ct-card-head">' +
            '<div><h3>Agent credentials</h3><p>Provision a scoped MCP agent actor for this workspace. New agents start read-only with messaging blocked.</p></div>' +
            '<button type="button" class="ct-btn sm" data-ct-action="openSetup">' + icon('compass') + 'MCP setup guide</button>' +
          '</div>' +
          '<div class="ct-card-pad">' +
            '<form data-ct-form="createAgent">' +
              '<div class="ct-form-row">' +
                '<label class="ct-field">Agent name' +
                  '<input id="ctAgentName" class="ct-input" name="name" type="text" maxlength="120" required placeholder="e.g. SDR Research Agent" value="' + esc(drafts.agentName || '') + '" ' + (!active ? 'disabled' : '') + '>' +
                '</label>' +
                '<button type="submit" class="ct-btn pri" ' + ((busyAction || !active) ? 'disabled' : '') + '>' + icon('key') + (busyAction === 'createAgent' ? 'Creating…' : 'Create agent token') + '</button>' +
              '</div>' +
            '</form>' +
            secretBox +
          '</div>' +
        '</div>'
      : '';

    // 4. Two-party ownership transfers (handoffs)
    const eligibleAdmins = members.filter(m => {
      const email = String(m?.email || '').trim().toLowerCase();
      return m?.enabled !== false && normRole(m?.role) === 'admin' && email && email !== String(S?.email || '').toLowerCase();
    });
    const soleWorkspace = orgWorkspaces().length <= 1;

    const transferRows = transfers.loading && !transfers.loaded
      ? '<div class="ct-empty">Checking pending transfers…</div>'
      : (transfers.error
          ? '<div class="ct-empty">' + esc(transfers.error) + '</div>'
          : (transfers.items.length
              ? transfers.items.map(t => {
                  const id = String(t?.id || '');
                  const wsName = String(t?.workspace || 'Workspace');
                  const email = String(t?.email || '');
                  const isAddressed = S?.email && email && email.toLowerCase() === String(S.email).toLowerCase();
                  const isConfirming = confirmAcceptTransferId === id;
                  const accepting = busyAction === 'acceptTransfer:' + id;
                  return '<div class="ct-row">' +
                    '<div class="ct-row-info">' +
                      '<strong>' + esc(wsName) + (isAddressed ? ' <span class="ct-chip good">For you</span>' : '') + '</strong>' +
                      '<small>' + esc(email) + ' · <span class="ct-mono">' + esc(id.slice(0, 12)) + '</span> · Spins out into a new 14-day direct trial</small>' +
                    '</div>' +
                    '<div class="ct-row-actions">' +
                      (!isConfirming
                        ? '<button type="button" class="ct-btn sm pri" data-ct-action="startAcceptTransfer" data-ct-id="' + esc(id) + '" ' + (busyAction ? 'disabled' : '') + '>Review &amp; accept</button>'
                        : '') +
                    '</div>' +
                    (isConfirming
                      ? '<div class="ct-confirm-strip is-handoff" role="alert">' +
                          '<div>' +
                            '<strong>Accept ownership of ' + esc(wsName) + '?</strong>' +
                            '<ul class="ct-mini-list">' +
                              '<li>All CRM contacts, notes, pipeline records, and history stay intact in a new 14-day direct trial organization you own.</li>' +
                              '<li>Prior agency members, agency agent links, delegations, and active campaign grants are revoked automatically.</li>' +
                              '<li>Active dispatches pause and live sender connections are suspended so you can re-verify senders safely.</li>' +
                            '</ul>' +
                          '</div>' +
                          '<div class="ct-row-actions">' +
                            '<button type="button" class="ct-btn sm" data-ct-action="cancelAcceptTransfer" ' + (busyAction ? 'disabled' : '') + '>Cancel</button>' +
                            '<button type="button" class="ct-btn sm pri" data-ct-action="acceptTransfer" data-ct-id="' + esc(id) + '" data-ct-workspace="' + esc(wsName) + '" ' + (busyAction ? 'disabled' : '') + '>' +
                              (accepting ? 'Accepting…' : 'Confirm &amp; accept transfer') +
                            '</button>' +
                          '</div>' +
                        '</div>'
                      : '') +
                  '</div>';
                }).join('')
              : '<div class="ct-empty">No pending ownership transfers addressed to you in this workspace.</div>'));

    const handoffReceipt = lastTransferOffer
      ? '<div class="ct-handoff-box ct-mt-10" role="status">' +
          '<div class="ct-handoff-head">' +
            '<strong>' + icon('swap') + ' Handoff offer pending for ' + esc(lastTransferOffer.email) + '</strong>' +
            '<button type="button" class="ct-iconbtn" data-ct-action="dismissLastTransfer" aria-label="Dismiss handoff summary">' + icon('close') + '</button>' +
          '</div>' +
          '<p>' + esc('Workspace "' + lastTransferOffer.workspace + '" will transfer once ' + lastTransferOffer.email + ' signs in and accepts.' + (lastTransferOffer.expires_at ? ' Offer expires ' + fmtDate(lastTransferOffer.expires_at) + '.' : ' Offer expires in 7 days.')) + '</p>' +
          '<div class="ct-row-actions">' +
            '<button type="button" class="ct-btn sm" data-ct-action="copySetupSnippet" data-ct-kind="handoffGuide" data-ct-label="Handoff instructions">' + icon('copy') + 'Copy handoff instructions</button>' +
          '</div>' +
        '</div>'
      : '';

    const candidateBar = eligibleAdmins.length
      ? '<div class="ct-handoff-candidates">' +
          '<span class="ct-dim-text">Eligible workspace admins:</span>' +
          eligibleAdmins.map(a =>
            '<button type="button" class="ct-pill" data-ct-action="pickTransferCandidate" data-ct-email="' + esc(a.email) + '" aria-pressed="' + (String(drafts.transferEmail || '').trim().toLowerCase() === String(a.email).toLowerCase()) + '">' + esc(a.email) + '</button>'
          ).join('') +
        '</div>'
      : '<div class="ct-note ct-mb-10"><strong>Prerequisite:</strong> The incoming client owner must first be an enabled <strong>Admin</strong> in this workspace. ' +
          (active ? '<button type="button" class="ct-inline-link" data-ct-action="prepareAdminInvite">Invite an Admin above →</button>' : '') +
        '</div>';

    const startTransferForm = owner && S.organization?.kind === 'agency'
      ? '<div class="ct-card-pad ct-divider">' +
          (soleWorkspace
            ? '<div class="ct-note ct-mb-10"><strong>Bootstrap workspace protected:</strong> An agency organization\'s original or sole workspace cannot be transferred. Switch to a managed client workspace to hand it off.</div>'
            : '') +
          candidateBar +
          '<form data-ct-form="startTransfer">' +
            '<div class="ct-form-row">' +
              '<label class="ct-field">Start two-party ownership handoff' +
                '<input id="ctTransferEmail" class="ct-input" name="email" type="email" maxlength="320" required placeholder="client-admin@company.invalid" value="' + esc(drafts.transferEmail || '') + '" ' + (!active ? 'disabled' : '') + '>' +
              '</label>' +
              '<button type="submit" class="ct-btn" ' + ((busyAction || !active) ? 'disabled' : '') + '>' + icon('swap') + (busyAction === 'startTransfer' ? 'Sending…' : 'Start transfer') + '</button>' +
            '</div>' +
          '</form>' +
          '<div class="ct-handoff-impact">' +
            '<div><strong>Preserved:</strong> Contacts, notes, pipeline records, campaigns, and history.</div>' +
            '<div><strong>Reset on accept:</strong> Prior agency members removed; agent links, delegations &amp; campaign grants revoked; live senders suspended; new 14-day direct trial starts.</div>' +
          '</div>' +
          handoffReceipt +
        '</div>'
      : '';

    const transfersCard =
      '<div class="ct-card" id="ctTransfersSection">' +
        '<div class="ct-card-head">' +
          '<div><h3>Ownership transfers &amp; client handoffs</h3><p>Two-party handoff expires in 7 days and requires the designated Admin to accept.</p></div>' +
          '<button type="button" class="ct-btn sm" data-ct-action="refreshTransfers" ' + (transfers.loading ? 'disabled' : '') + '>' + icon('refresh') + 'Refresh</button>' +
        '</div>' +
        startTransferForm +
        transferRows +
      '</div>';

    return inactiveBanner + seatLimitBanner + membersCard + brandCard + agentCard + transfersCard;
  }

  // ---------- Plan Comparison, Billing Modes, Returns & Failure Handling (#ctTab-billing) ----------

  function renderMeter(item) {
    const barCls = item.hasLimit ? (item.atLimit ? 'stop' : (item.nearLimit ? 'warn' : '')) : '';
    const subLine = item.hasLimit
      ? (item.atLimit
          ? '<span class="ct-meter-status stop">Limit reached</span>'
          : (item.nearLimit
              ? '<span class="ct-meter-status warn">' + esc(fmtNum(item.remaining)) + ' remaining (' + esc(item.pct) + '%)</span>'
              : '<span class="ct-meter-status">' + esc(fmtNum(item.remaining)) + ' remaining</span>'))
      : '<div class="ct-meter-uncapped">No hard cap</div>';
    return '<div class="ct-meter">' +
      '<div class="ct-meter-top">' +
        '<span>' + esc(item.label) + '</span>' +
        '<strong>' + esc(fmtNum(item.used)) + (item.hasLimit ? ' / ' + esc(fmtNum(item.limit)) : '') + '</strong>' +
      '</div>' +
      (item.hasLimit
        ? '<div class="ct-bar" role="progressbar" aria-label="' + esc(item.label) + ' usage" aria-valuenow="' + esc(item.used) + '" aria-valuemin="0" aria-valuemax="' + esc(item.limit) + '">' +
            '<div class="ct-bar-fill ' + barCls + '" style="width:' + item.pct + '%"></div>' +
          '</div>' + subLine
        : subLine) +
    '</div>';
  }

  function renderContactAction(contact, btnCls = 'ct-btn sm', topic = 'support') {
    if (contact.href) {
      const isExternal = /^https?:\/\//i.test(contact.href);
      return '<a class="' + btnCls + '" href="' + esc(contact.href) + '"' + (isExternal ? ' target="_blank" rel="noopener noreferrer"' : '') + '>' +
        esc(contact.label) + (isExternal ? icon('external') : '') + '</a>';
    }
    return '<button type="button" class="' + btnCls + '" data-ct-action="contactSupport" data-ct-topic="' + esc(topic) + '">Ask support</button>';
  }

  function renderBillingReturnBanner(plan, status) {
    if (!billingReturn) return '';
    const k = billingReturn.kind;
    let tone = '';
    let iconName = 'check';
    let title = '';
    let detail = '';

    if (k === 'checkout_return') {
      if (status === 'active') {
        tone = '';
        iconName = 'check';
        title = 'Subscription active on ' + humanize(plan) + ' plan.';
        detail = 'Stripe confirmed your subscription. Your updated workspace, seat, and contact limits are active.';
      } else {
        tone = 'warn';
        iconName = 'info';
        title = 'Returned from Stripe checkout.';
        detail = 'Access updates automatically once Stripe\'s signed webhook is processed — returning to this page never activates billing on its own.';
      }
    } else if (k === 'checkout_cancel') {
      tone = 'warn';
      iconName = 'alert';
      title = 'Checkout canceled.';
      detail = 'No payment was taken and your current plan and access remain unchanged.';
    } else if (k === 'portal_return') {
      tone = '';
      iconName = 'info';
      title = 'Returned from the billing portal.';
      detail = 'Any plan change, payment update, or cancellation appears once Stripe confirms the update.';
    } else {
      tone = 'err';
      iconName = 'alert';
      title = 'Billing flow did not complete.';
      detail = 'No access change occurred. Retry below or refresh status to inspect your current subscription.';
    }

    return '<div class="ct-banner ' + tone + '" role="' + (tone === 'err' ? 'alert' : 'status') + '" data-ct-billing-return="' + esc(k) + '">' +
      '<div class="ct-banner-main">' + icon(iconName) +
        '<span><strong>' + esc(title) + '</strong> ' + esc(detail) + '</span>' +
      '</div>' +
      '<div class="ct-row-actions">' +
        '<button type="button" class="ct-btn sm" data-ct-action="refreshBilling" ' + (busyAction ? 'disabled' : '') + '>' + icon('refresh') + (busyAction === 'refreshBilling' ? 'Refreshing…' : 'Refresh status') + '</button>' +
        '<button type="button" class="ct-iconbtn" data-ct-action="dismissBillingReturn" aria-label="Dismiss billing return notice">' + icon('close') + '</button>' +
      '</div>' +
    '</div>';
  }

  function renderBilling() {
    const org = S?.organization || {};
    const usage = S?.usage || {};
    const billing = S?.billing || {};
    const owner = isOrgOwner(S);
    const mode = resolvedBillingMode(); // 'unconfigured' | 'test' | 'live'
    const isLive = mode === 'live';
    const isTest = mode === 'test';
    const billingEnabled = isLive || isTest;
    const hasCustomer = Boolean(billing.customer) && billing.can_portal !== false;
    const plan = normRole(org.plan || billing.plan || 'trial');
    const isInternal = plan === 'internal';
    const status = normRole(org.status || billing.status || 'trialing');
    const subStatus = normRole(billing.subscription_status || '');
    const liveSub = hasLiveSubscription();
    const active = isSubscriptionActive();
    const trial = trialInfo(org.trial_ends_at || billing.trial_ends_at);
    const periodEndStr = fmtDate(billing.current_period_end);
    const cancelAtEnd = Boolean(billing.cancel_at_period_end);
    const contact = resolveContactConfig();
    const quota = usageQuotaSummary();
    const starterMeta = resolvePlanConfig('starter');
    const agencyMeta = resolvePlanConfig('agency');
    const trialMeta = resolvePlanConfig('trial');

    const statusCls = (status === 'active' && active && subStatus !== 'past_due' && subStatus !== 'unpaid')
      ? 'good'
      : (status === 'trialing' && !trial.expired ? 'warn' : 'stop');

    const subAlerts = [];
    if (subStatus === 'past_due' || subStatus === 'unpaid' || status === 'past_due' || status === 'unpaid') {
      subAlerts.push(
        '<div class="ct-banner err" role="alert">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Payment attention required (' + esc(humanize(subStatus || status)) + ').</strong> Update your payment method in the billing portal to avoid service interruption.</span>' +
          '</div>' +
          (owner && billingEnabled && hasCustomer && !isInternal
            ? '<button type="button" class="ct-btn sm pri" data-ct-action="portal" ' + (busyAction ? 'disabled' : '') + '>Update payment method</button>'
            : renderContactAction(contact)) +
        '</div>'
      );
    } else if (!active && !isInternal) {
      subAlerts.push(
        '<div class="ct-banner err" role="alert">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>' + esc(trial.expired ? 'Trial period ended.' : 'Subscription inactive (' + humanize(status) + ').') + '</strong> New writes, workspace creation, invites, and dispatch claims are paused. Reading existing records, opt-out suppressions, cancellations, and access revocations remain available.</span>' +
          '</div>' +
          (!billingEnabled ? renderContactAction(contact) : '') +
        '</div>'
      );
    } else if (cancelAtEnd && periodEndStr) {
      subAlerts.push(
        '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Cancellation scheduled for ' + esc(periodEndStr) + '.</strong> Access continues through the end of the current period; you can resume anytime in the billing portal.</span>' +
          '</div>' +
          (owner && billingEnabled && hasCustomer && !isInternal
            ? '<button type="button" class="ct-btn sm" data-ct-action="portal" ' + (busyAction ? 'disabled' : '') + '>Manage in portal</button>'
            : '') +
        '</div>'
      );
    } else if (status === 'trialing' && trial.endingSoon) {
      subAlerts.push(
        '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>' + esc(trial.text) + '.</strong> Choose a plan below' + (billingEnabled ? '' : ' or contact us') + ' before expiry to keep creating contacts, campaigns, and dispatches uninterrupted.</span>' +
          '</div>' +
          (!billingEnabled ? renderContactAction(contact) : '') +
        '</div>'
      );
    } else if (subStatus === 'incomplete') {
      subAlerts.push(
        '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('info') +
            '<span><strong>Subscription setup incomplete.</strong> Finish payment verification or refresh status after Stripe confirms the invoice.</span>' +
          '</div>' +
          '<button type="button" class="ct-btn sm" data-ct-action="refreshBilling" ' + (busyAction ? 'disabled' : '') + '>Refresh status</button>' +
        '</div>'
      );
    }

    if (quota.atLimit.length) {
      subAlerts.push(
        '<div class="ct-banner err" role="alert">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Plan limit reached:</strong> ' + esc(quota.atLimit.map(q => q.label + ' (' + fmtNum(q.used) + '/' + fmtNum(q.limit) + ')').join(', ')) + '. Upgrade your plan or free unused capacity to add more.</span>' +
          '</div>' +
        '</div>'
      );
    } else if (quota.nearLimit.length) {
      subAlerts.push(
        '<div class="ct-banner warn" role="status">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Approaching plan limit:</strong> ' + esc(quota.nearLimit.map(q => q.label + ' at ' + q.pct + '%').join(', ')) + '.</span>' +
          '</div>' +
        '</div>'
      );
    }

    const periodSummary = periodEndStr
      ? (cancelAtEnd ? 'Ends ' + periodEndStr : 'Renews ' + periodEndStr)
      : trial.text;

    const orgCard =
      '<div class="ct-card">' +
        '<div class="ct-card-head">' +
          '<div>' +
            '<h3>' + esc(org.name || 'Organization') + '</h3>' +
            '<p>' + esc(humanize(org.kind || 'direct')) + ' organization' + (periodSummary ? ' · ' + esc(periodSummary) : '') + '</p>' +
          '</div>' +
          '<div class="ct-row-actions">' +
            '<span class="ct-chip">' + esc(humanize(plan)) + ' plan</span>' +
            '<span class="ct-chip ' + statusCls + '"><span class="ct-status-dot"></span>' + esc(humanize(status)) + '</span>' +
            (subStatus && subStatus !== status ? '<span class="ct-chip">' + esc('Stripe: ' + humanize(subStatus)) + '</span>' : '') +
          '</div>' +
        '</div>' +
        '<div class="ct-meters">' +
          quota.rows.map(renderMeter).join('') +
        '</div>' +
        '<div class="ct-usage-extra">' +
          '<span>Emails: <strong>' + esc(fmtNum(usage.emails)) + '</strong></span>' +
          '<span>API calls: <strong>' + esc(fmtNum(usage.api_calls)) + '</strong></span>' +
          '<button type="button" class="ct-btn sm ghost ct-ml-auto" data-ct-action="refreshBilling" ' + (busyAction ? 'disabled' : '') + '>' + icon('refresh') + (busyAction === 'refreshBilling' ? 'Refreshing…' : 'Refresh status') + '</button>' +
        '</div>' +
      '</div>';

    const linkBox = billingLink
      ? '<div class="ct-urlbox" role="region" aria-label="' + esc(billingLink.mode === 'live' ? 'Stripe session link' : 'Stripe test session link') + '">' +
          '<div class="ct-urlbox-main">' +
            '<a class="ct-url-text" href="' + esc(billingLink.url) + '" target="_blank" rel="noopener noreferrer">' + esc(billingLink.url) + '</a>' +
            '<small>After finishing in Stripe, return to Harksome — access updates automatically via verified webhook.</small>' +
          '</div>' +
          '<a class="ct-btn sm pri" href="' + esc(billingLink.url) + '" target="_blank" rel="noopener noreferrer">' +
            icon('external') +
            (billingLink.kind === 'portal'
              ? (billingLink.mode === 'live' ? 'Open billing portal' : 'Open Stripe test portal')
              : (billingLink.mode === 'live' ? 'Open Stripe checkout' : 'Open Stripe test checkout')) +
          '</a>' +
          '<button type="button" class="ct-btn sm" data-ct-action="copyBillingUrl">' + icon('copy') + 'Copy</button>' +
        '</div>'
      : '';

    const errorRecoveryBox = billingError
      ? '<div class="ct-banner err ct-mt-14" role="alert" data-ct-billing-error="' + esc(billingError.action) + '">' +
          '<div class="ct-banner-main">' + icon('alert') +
            '<span><strong>Billing request failed.</strong> ' + esc(billingError.message) + '</span>' +
          '</div>' +
          '<div class="ct-row-actions">' +
            (billingError.suggestPortal && hasCustomer
              ? '<button type="button" class="ct-btn sm pri" data-ct-action="portal" ' + (busyAction ? 'disabled' : '') + '>Open billing portal</button>'
              : (billingError.action === 'checkout' && billingError.plan && billing.can_checkout !== false
                  ? '<button type="button" class="ct-btn sm" data-ct-action="checkout" data-ct-plan="' + esc(billingError.plan) + '" ' + (busyAction ? 'disabled' : '') + '>Try again</button>'
                  : (billingError.action === 'portal' && hasCustomer
                      ? '<button type="button" class="ct-btn sm" data-ct-action="portal" ' + (busyAction ? 'disabled' : '') + '>Try again</button>'
                      : ''))) +
            '<button type="button" class="ct-btn sm" data-ct-action="refreshBilling" ' + (busyAction ? 'disabled' : '') + '>Refresh status</button>' +
          '</div>' +
        '</div>'
      : '';

    function renderPlanPrice(meta) {
      if (meta.priceLabel) {
        return '<div class="ct-plan-price"><strong>' + esc(meta.priceLabel) + '</strong>' +
          (meta.interval ? '<small>/' + esc(meta.interval) + '</small>' : '') + '</div>';
      }
      if (contact.href) {
        const isExt = /^https?:\/\//i.test(contact.href);
        return '<div class="ct-plan-price"><a class="ct-inline-link" href="' + esc(contact.href) + '"' + (isExt ? ' target="_blank" rel="noopener noreferrer"' : '') + '>' + esc(contact.label) + '</a></div>';
      }
      return '<div class="ct-plan-price"><strong>' + esc(contact.label) + '</strong><small>Pricing configured per deployment</small></div>';
    }

    function renderPlanCta(planKey, meta) {
      const isCurrent = plan === planKey;
      if (!owner) {
        return '<span class="ct-dim-text">Owner access required</span>';
      }
      if (isInternal) {
        return '<span class="ct-chip">Managed internally</span>';
      }
      if (!billingEnabled) {
        return renderContactAction(contact, 'ct-btn sm', planKey);
      }
      if ((liveSub || billing.portal_required) && hasCustomer) {
        return '<button type="button" class="ct-btn ' + (isCurrent ? '' : 'pri') + '" data-ct-action="portal" ' + (busyAction ? 'disabled' : '') + '>' +
          (busyAction === 'portal' ? 'Opening portal…' : (isCurrent ? 'Manage in billing portal' : 'Switch in billing portal')) +
        '</button>';
      }
      if (billing.can_checkout === false || billing.plans?.[planKey]?.fits_current_usage === false) {
        return '<span class="ct-dim-text">' +
          (billing.plans?.[planKey]?.fits_current_usage === false ? 'Current usage exceeds this plan' : 'Checkout unavailable') + '</span>';
      }
      const label = meta.cta || (isLive
        ? (isCurrent ? 'Manage ' + humanize(planKey) : (plan === 'trial' ? 'Choose ' : 'Switch to ') + humanize(planKey))
        : 'Stripe test checkout · ' + humanize(planKey));
      return '<button type="button" class="ct-btn ' + (isCurrent ? '' : 'pri') + '" data-ct-action="checkout" data-ct-plan="' + planKey + '" ' + (busyAction ? 'disabled' : '') + '>' +
        (busyAction === 'checkout:' + planKey ? 'Starting checkout…' : esc(label)) +
      '</button>';
    }

    const planCards =
      '<div class="ct-plans">' +
        '<div class="ct-plan-card ' + (plan === 'starter' ? 'is-active' : '') + '" data-ct-plan-card="starter">' +
          '<div class="ct-plan-head">' +
            '<strong>One Company</strong>' +
            (plan === 'starter' ? '<span class="ct-chip good">Current</span>' : '<span class="ct-chip">Direct</span>') +
          '</div>' +
          renderPlanPrice(starterMeta) +
          '<p>Single-team CRM &amp; outreach oversight with governed approvals, workspace branding, and scoped MCP agents.</p>' +
          '<ul class="ct-plan-list">' +
            '<li>' + esc(fmtNum(starterMeta.workspaces)) + ' workspace · ' + esc(fmtNum(starterMeta.seats)) + ' seats · ' + esc(fmtNum(starterMeta.contacts)) + ' contacts</li>' +
            '<li>Expiring per-operation agent mandates &amp; OAuth 2.1</li>' +
            '<li>Simulation-first approvals; external delivery configured separately</li>' +
          '</ul>' +
          '<div class="ct-plan-cta">' + renderPlanCta('starter', starterMeta) + '</div>' +
        '</div>' +
        '<div class="ct-plan-card ' + (plan === 'agency' ? 'is-active' : '') + '" data-ct-plan-card="agency">' +
          '<div class="ct-plan-head">' +
            '<strong>Agency</strong>' +
            (plan === 'agency' ? '<span class="ct-chip good">Current</span>' : '<span class="ct-chip">Multi-client</span>') +
          '</div>' +
          renderPlanPrice(agencyMeta) +
          '<p>Isolated client workspaces, unified agency inbox, cross-workspace agent linking, and two-party client handoffs.</p>' +
          '<ul class="ct-plan-list">' +
            '<li>Up to ' + esc(fmtNum(agencyMeta.workspaces)) + ' workspaces · ' + esc(fmtNum(agencyMeta.seats)) + ' seats · ' + esc(fmtNum(agencyMeta.contacts)) + ' contacts</li>' +
            '<li>Per-client branding, roles, and ownership transfers</li>' +
            '<li>Unified cross-workspace review inbox &amp; scoped linked agents</li>' +
          '</ul>' +
          '<div class="ct-plan-cta">' + renderPlanCta('agency', agencyMeta) + '</div>' +
        '</div>' +
      '</div>';

    const comparisonTable =
      '<div class="ct-compare-wrap">' +
        '<table class="ct-table ct-compare-table" aria-label="Plan comparison">' +
          '<thead><tr>' +
            '<th>Capability</th>' +
            '<th>Trial (14 days)</th>' +
            '<th>One Company</th>' +
            '<th>Agency</th>' +
          '</tr></thead>' +
          '<tbody>' +
            '<tr><td>Workspaces</td><td>Up to ' + esc(fmtNum(trialMeta.workspaces)) + ' (agency) / 1 (direct)</td><td>' + esc(fmtNum(starterMeta.workspaces)) + '</td><td>Up to ' + esc(fmtNum(agencyMeta.workspaces)) + '</td></tr>' +
            '<tr><td>Seats</td><td>' + esc(fmtNum(trialMeta.seats)) + '</td><td>' + esc(fmtNum(starterMeta.seats)) + '</td><td>' + esc(fmtNum(agencyMeta.seats)) + '</td></tr>' +
            '<tr><td>Contacts</td><td>' + esc(fmtNum(trialMeta.contacts)) + '</td><td>' + esc(fmtNum(starterMeta.contacts)) + '</td><td>' + esc(fmtNum(agencyMeta.contacts)) + '</td></tr>' +
            '<tr><td>External MCP &amp; expiring mandates</td><td>Included</td><td>Included</td><td>Included</td></tr>' +
            '<tr><td>Unified inbox, agent linking &amp; client handoffs</td><td>Agency orgs</td><td>—</td><td>Included</td></tr>' +
            '<tr><td>Outbound delivery</td><td>Off by default</td><td>Off by default</td><td>Off by default</td></tr>' +
            '<tr><td>Pricing</td><td>Free 14-day trial</td><td>' + esc(starterMeta.priceLabel || contact.label) + '</td><td>' + esc(agencyMeta.priceLabel || contact.label) + '</td></tr>' +
          '</tbody>' +
        '</table>' +
      '</div>';

    let billingBody = '';
    if (!owner) {
      billingBody = '<div class="ct-note">Only the organization owner can change plans or open the billing portal.</div>' + comparisonTable;
    } else if (isInternal) {
      billingBody = '<div class="ct-note"><strong>Internal organization:</strong> Managed directly by platform administrators. Self-serve Stripe checkout and billing portal do not apply.</div>' + comparisonTable;
    } else if (!billingEnabled) {
      billingBody =
        '<div class="ct-note ct-mb-10"><strong>Billing is not enabled on this deployment.</strong> No active payments are collected here; plan upgrades and the billing portal are unavailable. ' +
          (contact.href ? '' : 'Contact us to arrange plan limits or billing activation.') +
        '</div>' +
        planCards +
        comparisonTable;
    } else {
      const portalDesc = hasCustomer
        ? (isLive
            ? 'Manage payment method, invoices, plan changes, or cancellation in the Stripe customer portal.'
            : 'Manage payment method and invoices in the Stripe test customer portal.')
        : (isLive
            ? 'Billing portal becomes available after starting your first subscription checkout.'
            : 'Billing portal becomes available after creating a Stripe test customer.');

      billingBody =
        planCards +
        '<div class="ct-portal-bar">' +
          '<span>' + esc(portalDesc) + '</span>' +
          '<button type="button" class="ct-btn" data-ct-action="portal" ' + ((!hasCustomer || busyAction) ? 'disabled' : '') + '>' +
            icon('card') + (busyAction === 'portal' ? 'Opening portal…' : 'Open billing portal') +
          '</button>' +
        '</div>' +
        linkBox +
        errorRecoveryBox +
        comparisonTable;
    }

    const modeBadge = isLive
      ? '<span class="ct-chip good" data-ct-billing-mode="live"><span class="ct-status-dot"></span>Stripe live billing</span>'
      : isTest
        ? '<span class="ct-chip warn" data-ct-billing-mode="test">Stripe test mode</span>'
        : '<span class="ct-chip" data-ct-billing-mode="unconfigured">Unconfigured</span>';

    const billingHeading = isLive
      ? { title: 'Plans &amp; Stripe billing', sub: 'Manage subscription upgrades, payment methods, and invoices. Billing never enables external outreach on its own.' }
      : isTest
        ? { title: 'Subscription &amp; Stripe test billing', sub: 'Test billing only — live payment collection is disabled.' }
        : { title: 'Plans &amp; billing', sub: 'No active payments are enabled on this deployment.' };

    const billingCard =
      '<div class="ct-card">' +
        '<div class="ct-card-head">' +
          '<div><h3>' + billingHeading.title + '</h3><p>' + esc(billingHeading.sub) + '</p></div>' +
          modeBadge +
        '</div>' +
        '<div class="ct-card-pad">' + billingBody + '</div>' +
      '</div>';

    return renderBillingReturnBanner(plan, status) + subAlerts.join('') + orgCard + billingCard;
  }

  function renderPlatformTable() {
    if (platform.loading && !platform.loaded) {
      return '<div class="ct-empty">Loading platform organizations…</div>';
    }
    if (platform.error) {
      return '<div class="ct-empty"><strong>Could not load platform dashboard</strong>' + esc(platform.error) +
        '<div class="ct-empty-action"><button type="button" class="ct-btn sm" data-ct-action="platformRefresh">Try again</button></div></div>';
    }
    const orgs = platform.data?.organizations || [];
    const q = platform.q.trim().toLowerCase();
    const rows = orgs.filter(o => {
      if (!o) return false;
      if (platform.plan !== 'all' && normRole(o.plan) !== platform.plan) return false;
      if (platform.status !== 'all' && normRole(o.status) !== platform.status) return false;
      if (q && !String(o.name || '').toLowerCase().includes(q)) return false;
      return true;
    });

    if (!rows.length) {
      return '<div class="ct-empty"><strong>No organizations match</strong>' +
        (orgs.length ? 'Adjust your search or filters.' : 'No organizations returned.') + '</div>';
    }

    return '<div class="ct-table-wrap"><table class="ct-table">' +
      '<thead><tr>' +
        '<th>Organization</th><th>Plan</th><th>Status</th>' +
        '<th class="num">Workspaces</th><th class="num">Seats</th><th class="num">Contacts</th>' +
      '</tr></thead>' +
      '<tbody>' +
      rows.map(o => {
        const st = normRole(o.status);
        const stCls = st === 'active' ? 'good' : (st === 'trialing' ? 'warn' : 'stop');
        return '<tr>' +
          '<td><strong>' + esc(o.name || 'Unnamed') + '</strong></td>' +
          '<td><span class="ct-chip">' + esc(humanize(o.plan)) + '</span></td>' +
          '<td><span class="ct-chip ' + stCls + '"><span class="ct-status-dot"></span>' + esc(humanize(o.status)) + '</span></td>' +
          '<td class="num">' + esc(fmtNum(o.workspaces)) + '</td>' +
          '<td class="num">' + esc(fmtNum(o.seats)) + '</td>' +
          '<td class="num">' + esc(fmtNum(o.contacts)) + '</td>' +
        '</tr>';
      }).join('') +
      '</tbody></table></div>';
  }

  function renderPlatform() {
    if (!isPlatformAdmin(S)) {
      return '<div class="ct-empty">Platform admin access required.</div>';
    }
    const orgs = platform.data?.organizations || [];
    const healthy = platform.data ? Boolean(platform.data.worker_healthy) : null;
    const totals = orgs.reduce((acc, o) => {
      acc.workspaces += Number(o?.workspaces) || 0;
      acc.seats += Number(o?.seats) || 0;
      acc.contacts += Number(o?.contacts) || 0;
      return acc;
    }, { workspaces: 0, seats: 0, contacts: 0 });
    const plans = [...new Set(orgs.map(o => normRole(o?.plan)).filter(Boolean))];
    const statuses = [...new Set(orgs.map(o => normRole(o?.status)).filter(Boolean))];

    const healthBanner = healthy !== null
      ? '<div class="ct-banner ' + (healthy ? '' : 'err') + '" role="status">' +
          '<div class="ct-banner-main">' + icon(healthy ? 'check' : 'alert') +
            '<span><strong>Background worker: ' + (healthy ? 'Healthy' : 'Degraded') + '</strong> · Read-only platform telemetry across all organizations.</span>' +
          '</div>' +
          '<span class="ct-chip ' + (healthy ? 'good' : 'stop') + '">Read-only</span>' +
        '</div>'
      : '';

    const kpis =
      '<div class="ct-kpis">' +
        '<div class="ct-kpi"><small>Organizations</small><strong>' + esc(fmtNum(orgs.length)) + '</strong></div>' +
        '<div class="ct-kpi"><small>Workspaces</small><strong>' + esc(fmtNum(totals.workspaces)) + '</strong></div>' +
        '<div class="ct-kpi"><small>Seats</small><strong>' + esc(fmtNum(totals.seats)) + '</strong></div>' +
        '<div class="ct-kpi"><small>Contacts</small><strong>' + esc(fmtNum(totals.contacts)) + '</strong></div>' +
      '</div>';

    const toolbar =
      '<div class="ct-toolbar">' +
        '<div class="ct-finder">' + icon('search') +
          '<input id="ctPlatformSearch" class="ct-input" type="search" placeholder="Search organizations…" value="' + esc(platform.q) + '" aria-label="Search organizations">' +
        '</div>' +
        '<select id="ctPlatformPlan" class="ct-select" aria-label="Filter by plan">' +
          '<option value="all"' + (platform.plan === 'all' ? ' selected' : '') + '>All plans</option>' +
          plans.map(p => '<option value="' + esc(p) + '"' + (platform.plan === p ? ' selected' : '') + '>' + esc(humanize(p)) + '</option>').join('') +
        '</select>' +
        '<select id="ctPlatformStatus" class="ct-select" aria-label="Filter by status">' +
          '<option value="all"' + (platform.status === 'all' ? ' selected' : '') + '>All statuses</option>' +
          statuses.map(st => '<option value="' + esc(st) + '"' + (platform.status === st ? ' selected' : '') + '>' + esc(humanize(st)) + '</option>').join('') +
        '</select>' +
        '<button type="button" class="ct-btn" data-ct-action="platformRefresh" ' + (platform.loading ? 'disabled' : '') + '>' +
          icon('refresh') + (platform.loading ? 'Refreshing…' : 'Refresh') +
        '</button>' +
      '</div>';

    return healthBanner + kpis + toolbar + '<div class="ct-card" id="ctPlatformTable">' + renderPlatformTable() + '</div>';
  }

  function renderOverlay() {
    const portal = document.getElementById('ctPortal');
    if (!portal || !isOpen || !S) return;

    const cur = currentWorkspace();
    const tabs = availableTabs();
    if (!tabs.some(t => t.id === activeTab)) activeTab = 'overview';

    const bodyEl = portal.querySelector('.ct-body');
    const prevScroll = bodyEl ? bodyEl.scrollTop : 0;

    const org = S.organization || {};
    const panelHtml =
      activeTab === 'overview' ? renderOverview()
      : activeTab === 'setup' ? renderSetup()
      : activeTab === 'inbox' ? renderInbox()
      : activeTab === 'access' ? renderAccess()
      : activeTab === 'billing' ? renderBilling()
      : renderPlatform();

    const bannerHtml = banner
      ? '<div class="ct-banner ' + (banner.type === 'err' ? 'err' : (banner.type === 'warn' ? 'warn' : '')) + '" role="' + (banner.type === 'err' ? 'alert' : 'status') + '">' +
          '<div class="ct-banner-main">' + icon(banner.type === 'err' || banner.type === 'warn' ? 'alert' : 'check') + '<span>' + esc(banner.text) + '</span></div>' +
          '<button type="button" class="ct-iconbtn" data-ct-action="dismissBanner" aria-label="Dismiss message">' + icon('close') + '</button>' +
        '</div>'
      : '';

    portal.innerHTML =
      '<div id="ctOverlay" class="ct-sheet" role="dialog" aria-modal="true" aria-labelledby="ctTitle">' +
        '<div class="ct-head">' +
          '<div class="ct-head-id">' +
            renderMark(cur, 'lg') +
            '<div class="ct-head-title">' +
              '<h2 id="ctTitle">' + esc(cur ? wsDisplayName(cur) : 'Workspaces') + '</h2>' +
              '<div class="ct-head-sub">' +
                (org.name ? '<span>' + esc(org.name) + '</span>' : '') +
                (S.email ? '<span>· ' + esc(S.email) + '</span>' : '') +
                '<span class="ct-chip">' + esc(humanize(S.role || 'member')) + '</span>' +
                (org.plan ? '<span class="ct-chip">' + esc(humanize(org.plan)) + '</span>' : '') +
              '</div>' +
            '</div>' +
          '</div>' +
          '<div class="ct-head-actions">' +
            '<button type="button" class="ct-iconbtn" data-ct-action="close" aria-label="Close workspaces panel">' + icon('close') + '</button>' +
          '</div>' +
        '</div>' +
        '<div class="ct-tabs-bar">' +
          '<div class="ct-tabs" role="tablist" aria-label="Workspace and agency sections">' +
            tabs.map(t =>
              '<button type="button" class="ct-tab" role="tab" id="ctTab-' + t.id + '" data-ct-tab="' + t.id + '" aria-selected="' + (activeTab === t.id) + '" aria-controls="ctPanel" tabindex="' + (activeTab === t.id ? '0' : '-1') + '">' +
                icon(t.icon) +
                '<span>' + esc(t.label) + '</span>' +
                (t.count > 0 ? '<span class="ct-tab-pill">' + esc(t.count) + '</span>' : (t.badgeText ? '<span class="ct-tab-pill is-quiet">' + esc(t.badgeText) + '</span>' : '')) +
              '</button>'
            ).join('') +
          '</div>' +
        '</div>' +
        '<div class="ct-body" id="ctPanel" role="tabpanel" aria-labelledby="ctTab-' + activeTab + '">' +
          bannerHtml +
          panelHtml +
        '</div>' +
        '<div class="ct-foot">' +
          '<span>' + esc(workspaces().length) + ' workspace' + (workspaces().length === 1 ? '' : 's') + (org.kind === 'agency' ? ' · Agency console' : ' · Harksome') + '</span>' +
          '<span>Press Esc to close</span>' +
        '</div>' +
      '</div>';

    wireLogoFallbacks(portal);
    const nextBody = portal.querySelector('.ct-body');
    if (nextBody && prevScroll > 0) nextBody.scrollTop = prevScroll;
  }

  // ---------- Public API: window.cometTenants ----------

  function configure(hooks) {
    if (!hooks || typeof hooks !== 'object') return;
    hostHooks = { ...hostHooks, ...hooks };
    if (S) {
      updateTriggers();
      renderMainStrips();
      if (isOpen && !isTypingInPortal()) renderOverlay();
    }
  }

  function mount(state, call, switchTo, hooks) {
    if (!state || typeof state !== 'object') return;
    const prevCurrent = S?.current;
    const prevEmail = S?.email;
    const prevRole = S?.role;
    S = cloneState(state);
    if (typeof call === 'function') callFn = call;
    if (typeof switchTo === 'function') switchToFn = switchTo;
    if (hooks && typeof hooks === 'object') {
      hostHooks = { ...hostHooks, ...hooks };
    }

    if (
      (prevCurrent && prevCurrent !== S.current) ||
      (prevEmail && prevEmail !== S.email) ||
      (prevRole && prevRole !== S.role)
    ) {
      revealedAgent = null;
      billingLink = null;
      billingError = null;
      lastInvited = null;
      lastTransferOffer = null;
      confirmRevokeEmail = '';
      confirmAcceptTransferId = '';
      setupSampleResult = null;
      setupCreatedAgentCount = 0;
      transfers.loaded = false;
      inbox.loaded = false;
      delete drafts.brandColor;
      delete drafts.brandDisplayName;
    }

    ensureTriggers();
    updateTriggers();
    detectUrlBillingReturn();
    renderMainStrips();

    if (isOpen) {
      if (isTypingInPortal()) {
        pendingRender = true;
      } else {
        renderOverlay();
      }
    }
  }

  function open(tab = null, trigger = null) {
    openOverlay(trigger, tab);
  }

  function close() {
    closeOverlay();
  }

  function handleBillingReturn(kind) {
    applyBillingReturn(kind, true);
  }

  function reset() {
    pendingWorkspace = null;
    sessionEpoch += 1;
    isOpen = false;
    pendingRender = false;
    busyAction = '';
    switchingId = '';
    S = null;
    callFn = null;
    switchToFn = null;
    activeTab = 'overview';
    lastTrigger = null;
    billingReturn = null;
    checkedUrlBilling = false;
    setupDismissed = false;
    setupSnippetMode = 'mcp';
    setupCreatedAgentCount = 0;
    showRoleCompare = false;
    memberFilter = '';
    clearVolatileSessionArtifacts();
    overviewFilter = { q: '', kind: 'all', attention: 'all', sort: 'default' };
    inbox = { loaded: false, loading: false, error: '', items: [], q: '', workspace: 'all', kind: 'all' };
    transfers = { loaded: false, loading: false, error: '', items: [] };
    platform = { loaded: false, loading: false, error: '', data: null, q: '', plan: 'all', status: 'all' };

    document.body?.classList?.remove('ct-open');
    document.getElementById('ctSideTrigger')?.remove();
    document.getElementById('ctMobileTrigger')?.remove();
    removeMainStrips();
    const portal = document.getElementById('ctPortal');
    if (portal) portal.remove();
    portalListenersBound = false;
  }

  window.cometTenants = {
    mount,
    reset,
    configure,
    open,
    close,
    isOpen: () => isOpen,
    getActiveTab: () => activeTab,
    getOnboardingState: () => (S ? computeOnboardingState() : null),
    handleBillingReturn
  };
})();
