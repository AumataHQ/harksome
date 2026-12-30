/**
 * Harksome scoped agent permission grants, linked-agent inspector, and OAuth revocation modal.
 *
 * Exposed JS hooks for host-console integration (`window.CometMandates`, frozen):
 *
 *   window.CometMandates.open(options)
 *     - `agents`: Array of workspace agent records (`{ id, name, enabled, ... }`).
 *     - `workspaceId`: Current workspace UUID string.
 *     - `workspaceName`: Current workspace display name.
 *     - `role` / `isOwner`: Owner gate (`isOwner: false` opens in read-only inspection mode).
 *     - `call(payload)`: `/api/mandates` dispatcher (`{ action: 'list' | 'replace' | 'revoke', ... }`).
 *     - `oauth` / `oauthCall`: Optional separate OAuth connections contract (`{ list, revoke }`).
 *     - `initialAgentId` / `agentId`: Optional agent UUID to pre-select.
 *     - `initialTab`: Optional `'grants' | 'oauth'` (uses `'oauth'` only when `oauth` contract is set).
 *     - `subscriptionActive`: Optional boolean (`false` pauses new grants while keeping revocation active).
 *     - `mcpUrl`: Optional Streamable HTTP `/mcp` endpoint override for the connection guide.
 *     - `onCreateAgent`: Optional callback invoked from the 0-agent guided setup CTA (falls back to
 *       `window.cometTenants?.open('access')` when available).
 *     - `onOpenBilling`: Optional callback invoked from the inactive-subscription CTA (falls back to
 *       `window.cometTenants?.open('billing')` when available).
 *     - `onClose`: Optional callback invoked when the dialog closes.
 *     - `onChange`: Optional callback invoked after grant/revoke mutations.
 *
 *   window.CometMandates.close()
 *     - Closes the dialog and immediately wipes all volatile state.
 *   window.CometMandates.isOpen() -> boolean
 *   window.CometMandates.getState() -> { isOpen, workspaceId, activeTab, selectedAgentId, activeGrantCount, agentCount }
 */
(() => {
  'use strict';

  const SVG_NS = 'http://www.w3.org/2000/svg';
  const ICONS = {
    shield: 'M12 2l8 3v6c0 5-4 9-8 11-4-2-8-6-8-11V5zM9 12l2 2 4-4',
    close: 'M6 6l12 12M6 18L18 6',
    search: 'M17 10a7 7 0 1 0-14 0 7 7 0 1 0 14 0M15 15l6 6',
    refresh: 'M20 5v6h-6M4 19v-6h6M4 9a8.5 8.5 0 0 1 16 1M20 15a8.5 8.5 0 0 1-16-1',
    clock: 'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M12 7v5l3 2',
    alert: 'M12 9v4m0 4h.01M10.3 3.9L1.8 18.2A2 2 0 0 0 3.5 21h17a2 2 0 0 0 1.7-2.8L13.7 3.9a2 2 0 0 0-3.4 0z',
    check: 'M5 12l4.5 4.5L20 6',
    link: 'M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71',
    bot: 'M8 7V5a4 4 0 0 1 8 0v2M4 10a3 3 0 0 1 3-3h10a3 3 0 0 1 3 3v7a3 3 0 0 1-3 3H7a3 3 0 0 1-3-3zM9 12v3m6-3v3M1.5 12v3m21-3v3',
    lock: 'M5 10h14v11H5zM8 10V7a4 4 0 0 1 8 0v3M12 14v3',
    back: 'M20 12H4m7-7-7 7 7 7',
    key: 'M15 7a4 4 0 1 0-3.87 5L4 19v2h3v-2h2v-2h2l1.13-1.13A4 4 0 0 0 15 7z',
    info: 'M12 16v-4m0-4h.01M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0',
    copy: 'M9 9h10v11H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1'
  };

  const EXPIRY_PRESETS = [
    { id: '1h', label: '1 hour', ms: 3600 * 1000 },
    { id: '8h', label: '8 hours', ms: 8 * 3600 * 1000 },
    { id: '24h', label: '24 hours', ms: 24 * 3600 * 1000 },
    { id: '7d', label: '7 days', ms: 7 * 86400 * 1000 },
    { id: '30d', label: '30 days', ms: 30 * 86400 * 1000 },
    { id: 'custom', label: 'Custom', ms: 0 }
  ];

  const LONG_GRANT_MS = 30 * 86400 * 1000;
  const EXPIRING_SOON_MS = 24 * 3600 * 1000;
  const LINKED_NAME_RE = /^(.+?)\s+\(linked(?:\s+from\s+(.+?))?\)(?:\s+\[([A-Za-z0-9_-]+)\])?$/i;

  const READ_VERBS = new Set([
    'read', 'list', 'get', 'search', 'find', 'view', 'inspect', 'status',
    'history', 'report', 'count', 'preview', 'context', 'since', 'check',
    'audience', 'reachability', 'identity', 'summary', 'metrics', 'analytics',
    'show', 'describe', 'fetch', 'query', 'lookup'
  ]);
  const WRITE_VERBS = new Set([
    'write', 'create', 'update', 'edit', 'save', 'patch', 'upsert', 'set',
    'add', 'append', 'schedule', 'claim', 'complete', 'suppress', 'merge',
    'import', 'manage', 'mutate', 'execute', 'run', 'invoke', 'link',
    'prepare', 'record', 'post', 'put', 'modify', 'assign', 'enable', 'disable'
  ]);
  const DESTRUCTIVE_TOKENS = new Set([
    'delete', 'destroy', 'purge', 'drop', 'wipe', 'remove', 'revoke',
    'unlink', 'cancel', 'erase', 'reset', 'terminate'
  ]);
  const PRIVILEGE_TOKENS = new Set([
    'admin', 'owner', 'root', 'superuser', 'wildcard', 'all', 'delegation',
    'delegate', 'delegated', 'grant', 'grants', 'mandate', 'mandates',
    'permission', 'permissions', 'role', 'roles', 'transfer', 'transfers'
  ]);
  const SECRET_TOKENS = new Set([
    'secret', 'secrets', 'token', 'tokens', 'credential', 'credentials',
    'password', 'key', 'keys', 'apikey'
  ]);
  const BILLING_TOKENS = new Set([
    'billing', 'payment', 'payments', 'stripe', 'charge', 'invoice', 'checkout', 'payout'
  ]);
  const OUTREACH_SEND_TOKENS = new Set([
    'send', 'deliver', 'delivery', 'dispatch', 'publish', 'broadcast',
    'broadcasts', 'outreach', 'message', 'messages', 'newsletter',
    'newsletters', 'campaign', 'campaigns', 'plan', 'plans', 'linkedin',
    'invite', 'invitation', 'invitations', 'email', 'emails', 'reach',
    'subscription', 'subscriptions', 'unsubscribe'
  ]);
  const BULK_TOKENS = new Set(['bulk', 'batch', 'export', 'dump', 'mass']);

  const DOMAIN_GROUPS = [
    { id: 'contacts', label: 'Contacts & People', tokens: ['contact', 'contacts', 'person', 'people', 'memory', 'subscription', 'subscriptions', 'audience', 'audiences', 'lead', 'leads'] },
    { id: 'records', label: 'Records & Pipeline', tokens: ['record', 'records', 'deal', 'deals', 'company', 'companies', 'task', 'tasks', 'meeting', 'meetings', 'ticket', 'tickets', 'field', 'fields', 'goal', 'goals', 'pipeline', 'note', 'notes', 'wake', 'wakeup', 'wakeups'] },
    { id: 'messaging', label: 'Messaging & Outreach', tokens: ['message', 'messages', 'outreach', 'send', 'sender', 'senders', 'delivery', 'reply', 'replies', 'thread', 'threads', 'linkedin', 'invitation', 'invitations', 'email', 'reach'] },
    { id: 'campaigns', label: 'Campaigns & Newsletters', tokens: ['campaign', 'campaigns', 'plan', 'plans', 'newsletter', 'newsletters', 'edition', 'editions', 'broadcast', 'broadcasts'] },
    { id: 'activity', label: 'Activity, Events & Analytics', tokens: ['event', 'events', 'analytics', 'metric', 'metrics', 'report', 'reports', 'audit', 'activity', 'history'] },
    { id: 'admin', label: 'Administration & Access', tokens: ['agent', 'agents', 'admin', 'delegation', 'grant', 'grants', 'mandate', 'mandates', 'oauth', 'workspace', 'workspaces', 'tenant', 'member', 'members', 'billing', 'payment', 'payments', 'transfer', 'permission', 'permissions', 'identity', 'batch', 'bulk'] }
  ];

  // ---------- Pure DOM Helpers (DOM-node construction only, no HTML string injection) ----------

  function svgIcon(name, sizeCls) {
    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('class', sizeCls ? 'cm-icon ' + sizeCls : 'cm-icon');
    const path = document.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', ICONS[name] || ICONS.shield);
    svg.appendChild(path);
    return svg;
  }

  function el(tag, opts, ...children) {
    const node = document.createElement(tag);
    if (opts && typeof opts === 'object') {
      if (opts.cls) node.className = opts.cls;
      if (opts.id) node.id = opts.id;
      if (opts.text !== undefined) node.textContent = String(opts.text);
      if (opts.type !== undefined) node.type = opts.type;
      if (opts.value !== undefined) node.value = String(opts.value);
      if (opts.placeholder !== undefined) node.placeholder = String(opts.placeholder);
      if (opts.disabled !== undefined) node.disabled = Boolean(opts.disabled);
      if (opts.checked !== undefined) node.checked = Boolean(opts.checked);
      if (opts.hidden !== undefined) node.hidden = Boolean(opts.hidden);
      if (opts.title !== undefined) node.title = String(opts.title);
      if (opts.forId !== undefined) node.htmlFor = String(opts.forId);
      if (opts.attrs) {
        for (const [k, v] of Object.entries(opts.attrs)) {
          if (v !== undefined && v !== null && v !== false) {
            node.setAttribute(k, v === true ? '' : String(v));
          }
        }
      }
      if (opts.on) {
        for (const [evt, fn] of Object.entries(opts.on)) {
          if (typeof fn === 'function') node.addEventListener(evt, fn);
        }
      }
    }
    for (const child of children) {
      if (child === null || child === undefined || child === false) continue;
      if (Array.isArray(child)) {
        for (const nested of child) {
          if (nested !== null && nested !== undefined && nested !== false) {
            node.appendChild(typeof nested === 'string' || typeof nested === 'number'
              ? document.createTextNode(String(nested))
              : nested);
          }
        }
      } else {
        node.appendChild(typeof child === 'string' || typeof child === 'number'
          ? document.createTextNode(String(child))
          : child);
      }
    }
    return node;
  }

  function makeChip(text, tone, withDot) {
    return el(
      'span',
      { cls: 'cm-chip' + (tone ? ' ' + tone : '') },
      withDot ? el('span', { cls: 'cm-dot', attrs: { 'aria-hidden': 'true' } }) : null,
      String(text)
    );
  }

  function shortId(id) {
    const s = String(id || '').trim();
    if (s.length <= 14) return s;
    return s.slice(0, 8) + '…' + s.slice(-4);
  }

  function humanizeToken(raw) {
    const s = String(raw || '').trim();
    if (!s) return '—';
    return s
      .replace(/([a-z0-9])([A-Z])/g, '$1 $2')
      .replace(/[:._/-]+/g, ' ')
      .replace(/\s+/g, ' ')
      .trim()
      .replace(/\b\w/g, m => m.toUpperCase());
  }

  // ---------- Operation Risk & Domain Classifier ----------

  function tokenizeOperation(op) {
    return String(op || '')
      .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
      .toLowerCase()
      .split(/[:._/\-\s]+/)
      .filter(Boolean);
  }

  function resolveDomainGroup(tokens) {
    for (const grp of DOMAIN_GROUPS) {
      if (tokens.some(t => grp.tokens.includes(t))) {
        return { id: grp.id, label: grp.label };
      }
    }
    return { id: 'other', label: 'Other Operations' };
  }

  function classifyOperation(op) {
    const raw = String(op || '').trim();
    const tokens = tokenizeOperation(raw.replace(/^(owner|console)_/, ''));
    const group = resolveDomainGroup(tokens);
    const title = humanizeToken(raw.replace(/^(owner|console|tenant)_/, ''));
    if (state.metadata?.[raw]?.read_only) {
      return { op:raw, title, group, risk:'low', riskLabel:'Read-only',
        summary:state.metadata[raw].description, advisory:'This operation reads workspace data.' };
    }

    const isWildcard = raw === '*' || raw.includes('*') || tokens.includes('all');
    const hasRead = tokens.some(t => READ_VERBS.has(t));
    const hasWrite = tokens.some(t => WRITE_VERBS.has(t));
    const hasDestructive = tokens.some(t => DESTRUCTIVE_TOKENS.has(t));
    const hasPrivilege = tokens.some(t => PRIVILEGE_TOKENS.has(t));
    const hasSecret = tokens.some(t => SECRET_TOKENS.has(t));
    const hasBilling = tokens.some(t => BILLING_TOKENS.has(t));
    const hasOutreach = tokens.some(t => OUTREACH_SEND_TOKENS.has(t));
    const hasBulk = tokens.some(t => BULK_TOKENS.has(t));
    const hasOAuth = tokens.includes('oauth');
    const hasExport = tokens.includes('export') || tokens.includes('dump');

    const strictlyReadOnly = hasRead && !hasWrite && !hasDestructive && !isWildcard && !hasExport
      && !tokens.includes('send') && !tokens.includes('publish') && !tokens.includes('broadcast')
      && !tokens.includes('dispatch') && !tokens.includes('deliver');

    if (isWildcard) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Broad or wildcard scope granting wide workspace authority.',
        advisory: 'Wildcard or broad scopes bypass least-privilege boundaries; prefer explicit operation grants.'
      };
    }

    if (hasSecret) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Touches credentials, tokens, or secret material.',
        advisory: 'Credential or secret scopes carry elevated exposure risk; grant only when strictly required and keep expiration short.'
      };
    }

    if (strictlyReadOnly) {
      if (hasBilling || hasOAuth || hasPrivilege) {
        return {
          op: raw, title, group, risk: 'medium', riskLabel: 'Sensitive read',
          summary: 'Read-only access to sensitive authorization, access, or billing metadata.',
          advisory: 'Sensitive read scopes expose access configuration or billing metadata in this workspace.'
        };
      }
      return {
        op: raw, title, group, risk: 'low', riskLabel: 'Read-only',
        summary: 'Inspects workspace records or status without modifying state.',
        advisory: ''
      };
    }

    if (hasBilling) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Billing or payment-related scope; server controls still govern payment safeguards.',
        advisory: 'Billing-related scopes are high risk. Harksome server policy still blocks unauthorized live payment actions.'
      };
    }

    if (hasDestructive) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Can delete, revoke, cancel, or irreversibly remove workspace state.',
        advisory: 'Destructive scopes can remove or cancel workspace records and grants.'
      };
    }

    if (hasPrivilege || hasOAuth) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Can alter permissions, delegations, grants, or OAuth access.',
        advisory: 'Privilege-sensitive scopes affect agent or workspace access controls.'
      };
    }

    if (hasExport) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Can export workspace contact or CRM data in bulk.',
        advisory: 'Export scopes allow bulk extraction of workspace data.'
      };
    }

    if (hasOutreach) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Touches messaging, outreach plans, campaigns, or subscriber state.',
        advisory: 'Outreach and messaging scopes carry external impact risk; server-side delivery locks and owner approval rules still apply.'
      };
    }

    if (hasBulk) {
      return {
        op: raw, title, group, risk: 'high', riskLabel: 'High risk',
        summary: 'Can apply bulk or batch mutations across multiple workspace records.',
        advisory: 'Batch scopes amplify blast radius across many records in a single call.'
      };
    }

    if (hasWrite) {
      return {
        op: raw, title, group, risk: 'medium', riskLabel: 'Workspace write',
        summary: 'Can create or modify CRM records within this workspace.',
        advisory: 'Write scopes allow the agent to mutate CRM data in this workspace until the grant expires or is revoked.'
      };
    }

    return {
      op: raw, title, group, risk: 'medium', riskLabel: 'Review scope',
      summary: 'Custom or specialized workspace operation; verify expected blast radius before granting.',
      advisory: 'Verify server policy for specialized operation "' + raw + '" before granting.'
    };
  }

  function riskChipTone(risk) {
    if (risk === 'high') return 'stop';
    if (risk === 'medium') return 'warn';
    return 'good';
  }

  // ---------- Time & Expiration Helpers ----------

  function parseIsoMs(val) {
    if (!val) return NaN;
    const ms = Date.parse(String(val));
    return Number.isFinite(ms) ? ms : NaN;
  }

  function fmtDateTime(val) {
    const ms = typeof val === 'number' ? val : parseIsoMs(val);
    if (!Number.isFinite(ms)) return '—';
    return new Date(ms).toLocaleString(undefined, {
      year: 'numeric', month: 'short', day: 'numeric',
      hour: 'numeric', minute: '2-digit'
    });
  }

  function fmtDurationMs(ms) {
    const abs = Math.abs(ms);
    if (abs < 60 * 1000) return 'less than 1 minute';
    const mins = Math.round(abs / 60000);
    if (mins < 60) return mins + ' minute' + (mins === 1 ? '' : 's');
    const hrs = Math.floor(mins / 60);
    const remMins = mins % 60;
    if (hrs < 48) {
      return remMins >= 5
        ? hrs + 'h ' + remMins + 'm'
        : hrs + ' hour' + (hrs === 1 ? '' : 's');
    }
    const days = Math.round(hrs / 24);
    return days + ' day' + (days === 1 ? '' : 's');
  }

  function toDateTimeLocalValue(date) {
    if (!(date instanceof Date) || !Number.isFinite(date.valueOf())) return '';
    const pad = n => String(n).padStart(2, '0');
    return date.getFullYear() + '-' + pad(date.getMonth() + 1) + '-' + pad(date.getDate()) +
      'T' + pad(date.getHours()) + ':' + pad(date.getMinutes());
  }

  function parseDateTimeLocal(str) {
    const raw = String(str || '').trim();
    if (!raw) return null;
    const d = new Date(raw);
    return Number.isFinite(d.valueOf()) ? d : null;
  }

  function safeMcpEndpoint(raw) {
    const s = String(raw || '').trim();
    if (s) {
      try {
        const u = new URL(s);
        if (!u.username && !u.password && (u.protocol === 'https:' || (u.protocol === 'http:' && (u.hostname === 'localhost' || u.hostname === '127.0.0.1')))) {
          return u.toString();
        }
      } catch {}
    }
    if (typeof location !== 'undefined' && location.origin && /^https?:\/\//i.test(location.origin)) {
      return location.origin.replace(/\/+$/, '') + '/mcp';
    }
    return 'https://your-harksome-host/mcp';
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

  // ---------- Agent & Grant Normalizers ----------

  function normalizeAgent(raw) {
    if (!raw || typeof raw !== 'object') return null;
    const id = String(raw.id || '').trim();
    if (!id) return null;
    const rawName = String(raw.name || '').trim() || ('Agent ' + shortId(id));
    const match = LINKED_NAME_RE.exec(rawName);
    const explicitLinked = Boolean(
      raw.linked || raw.is_linked || raw.source_workspace || raw.source_workspace_name ||
      raw.source_workspace_id || raw.source_agent_id || raw.origin === 'linked'
    );
    const isLinked = explicitLinked || Boolean(match);
    const displayName = match ? match[1].trim() : rawName;
    const sourceWorkspace = String(
      raw.source_workspace_name || raw.source_workspace || (match && match[2] ? match[2].trim() : '')
    ).trim();
    const linkTag = match && match[3] ? match[3].trim() : '';

    return {
      id,
      name: rawName,
      displayName,
      enabled: Boolean(raw.enabled),
      isLinked,
      sourceWorkspace,
      sourceWorkspaceId: raw.source_workspace_id ? String(raw.source_workspace_id) : '',
      sourceAgentId: raw.source_agent_id ? String(raw.source_agent_id) : '',
      linkTag,
      unlisted: Boolean(raw.unlisted),
      canWrite: typeof raw.can_write === 'boolean' ? raw.can_write : null,
      canPublish: typeof raw.can_publish === 'boolean' ? raw.can_publish : null,
      sendMode: typeof raw.send_mode === 'string' ? raw.send_mode : '',
      autonomyMode: typeof raw.autonomy_mode === 'string' ? raw.autonomy_mode : '',
      lastActiveAt: raw.last_active_at || null,
      administeredBy: Array.isArray(raw.administered_by) ? raw.administered_by.map(String) : null,
      administers: Array.isArray(raw.administers) ? raw.administers.map(String) : null
    };
  }

  function normalizeGrant(raw) {
    if (!raw || typeof raw !== 'object') return null;
    const agentId = String(raw.agent_id || '').trim();
    if (!agentId) return null;
    const ops = Array.isArray(raw.operations)
      ? [...new Set(raw.operations.map(o => String(o || '').trim()).filter(Boolean))]
      : [];
    const expiresAt = raw.expires_at ? String(raw.expires_at).trim() : '';
    const expiresMs = parseIsoMs(expiresAt);
    const revokedAt = raw.revoked_at ? String(raw.revoked_at).trim() : '';
    const explicitStatus = String(raw.status || '').trim().toLowerCase();
    const expired = Number.isFinite(expiresMs) ? expiresMs <= Date.now() : false;
    const revoked = Boolean(revokedAt) || explicitStatus === 'revoked';
    const active = !revoked && !expired && ops.length > 0;
    return {
      agent_id: agentId,
      operations: ops,
      expires_at: expiresAt,
      expiresMs,
      revokedAt,
      createdAt: raw.created_at || raw.granted_at || null,
      updatedAt: raw.updated_at || null,
      grantedBy: raw.granted_by || null,
      revoked,
      expired,
      active
    };
  }

  function grantForAgent(agentId) {
    const matches = state.grants.filter(g => g.agent_id === agentId);
    if (!matches.length) return null;
    const activeOnes = matches.filter(g => g.active);
    if (activeOnes.length === 1) return activeOnes[0];
    if (activeOnes.length > 1) {
      const mergedOps = [...new Set(activeOnes.flatMap(g => g.operations))];
      const earliest = activeOnes.reduce((min, g) => (
        Number.isFinite(g.expiresMs) && (!Number.isFinite(min.expiresMs) || g.expiresMs < min.expiresMs) ? g : min
      ), activeOnes[0]);
      return { ...earliest, operations: mergedOps, active: true };
    }
    return matches[0];
  }

  function normalizeOAuthContract(opts) {
    if (opts && opts.oauth && typeof opts.oauth === 'object') {
      const listFn = typeof opts.oauth.list === 'function' ? opts.oauth.list : null;
      const revokeFn = typeof opts.oauth.revoke === 'function' ? opts.oauth.revoke : null;
      if (listFn || revokeFn) {
        return {
          list: listFn ? () => Promise.resolve(listFn()) : null,
          revoke: revokeFn ? (id, conn) => Promise.resolve(revokeFn(id, conn)) : null
        };
      }
    }
    if (opts && typeof opts.oauthCall === 'function') {
      const fn = opts.oauthCall;
      return {
        list: () => Promise.resolve(fn({ action: 'list' })),
        revoke: id => Promise.resolve(fn({ action: 'revoke', connection_id: id }))
      };
    }
    return null;
  }

  function normalizeOAuthConnection(raw) {
    if (!raw || typeof raw !== 'object') return null;
    const id = String(raw.id || raw.connection_id || raw.grant_id || raw.token_id || '').trim();
    if (!id) return null;
    const scopes = Array.isArray(raw.scopes)
      ? raw.scopes.map(s => String(s || '').trim()).filter(Boolean)
      : (typeof raw.scope === 'string' ? raw.scope.split(/[\s,]+/).map(s => s.trim()).filter(Boolean) : []);
    const expiresAt = raw.expires_at ? String(raw.expires_at).trim() : '';
    const expiresMs = parseIsoMs(expiresAt);
    const revokedAt = raw.revoked_at ? String(raw.revoked_at).trim() : '';
    const rawStatus = String(raw.status || '').trim().toLowerCase();
    const revoked = Boolean(revokedAt) || rawStatus === 'revoked';
    const expired = !revoked && Number.isFinite(expiresMs) && expiresMs <= Date.now();
    return {
      id,
      clientName: String(raw.client_name || raw.app_name || raw.name || raw.client_id || 'OAuth client').trim(),
      clientId: String(raw.client_id || '').trim(),
      agentId: String(raw.agent_id || '').trim(),
      agentName: String(raw.agent_name || '').trim(),
      scopes,
      createdAt: raw.created_at || raw.authorized_at || null,
      lastUsedAt: raw.last_used_at || null,
      expiresAt,
      expiresMs,
      revokedAt,
      revoked,
      expired,
      active: !revoked && !expired
    };
  }

  // ---------- Volatile In-Memory State (wiped on close / logout / switch) ----------

  let sessionEpoch = 0;
  let docKeyBound = false;
  let refs = {};

  function freshState() {
    return {
      isOpen: false,
      workspaceId: '',
      workspaceName: '',
      isOwner: true,
      subscriptionActive: true,
      mcpUrl: '',
      callFn: null,
      oauthAdapter: null,
      onCloseCb: null,
      onChangeCb: null,
      onCreateAgentCb: null,
      onOpenBillingCb: null,
      lastTrigger: null,
      agents: [],
      operations: [],
      grants: [],
      grantsLoaded: false,
      grantsLoading: false,
      grantsError: '',
      selectedAgentId: '',
      draftOps: new Set(),
      draftExpiryPreset: '24h',
      draftCustomExpiry: '',
      agentQuery: '',
      agentFilter: 'all',
      opQuery: '',
      opRiskFilter: 'all',
      confirmRevokeAgentId: '',
      busyAction: '',
      banner: null,
      formError: '',
      activeTab: 'grants',
      mobileViewingDetail: false,
      oauth: {
        loaded: false,
        loading: false,
        error: '',
        query: '',
        connections: [],
        confirmRevokeId: ''
      }
    };
  }

  let state = freshState();

  function allInspectableAgents() {
    const byId = new Map();
    for (const ag of state.agents) {
      byId.set(ag.id, ag);
    }
    for (const g of state.grants) {
      if (!byId.has(g.agent_id)) {
        const synth = normalizeAgent({
          id: g.agent_id,
          name: 'Unlisted agent (' + shortId(g.agent_id) + ')',
          enabled: false,
          unlisted: true
        });
        if (synth) byId.set(synth.id, synth);
      }
    }
    return [...byId.values()];
  }

  function selectedAgent() {
    const all = allInspectableAgents();
    return all.find(a => a.id === state.selectedAgentId) || null;
  }

  function resetDraftForAgent(agentId) {
    state.draftOps = new Set();
    state.opQuery = '';
    state.opRiskFilter = 'all';
    state.formError = '';
    state.confirmRevokeAgentId = '';

    const activeGrant = agentId ? grantForAgent(agentId) : null;
    if (activeGrant && activeGrant.active) {
      // Populate ONLY already-active granted operations; NEVER precheck any new permission.
      const grantable = new Set(state.operations);
      for (const op of activeGrant.operations) {
        if (grantable.has(op)) state.draftOps.add(op);
      }
      if (Number.isFinite(activeGrant.expiresMs) && activeGrant.expiresMs > Date.now()) {
        state.draftExpiryPreset = 'existing';
        state.draftCustomExpiry = toDateTimeLocalValue(new Date(activeGrant.expiresMs));
      } else {
        state.draftExpiryPreset = '24h';
        state.draftCustomExpiry = toDateTimeLocalValue(new Date(Date.now() + 24 * 3600 * 1000));
      }
    } else {
      // No active grant (or expired/revoked): strictly ZERO checkboxes checked.
      state.draftExpiryPreset = '24h';
      state.draftCustomExpiry = toDateTimeLocalValue(new Date(Date.now() + 24 * 3600 * 1000));
    }
  }

  function computeDraftExpiry() {
    const now = Date.now();
    if (state.draftExpiryPreset === 'existing') {
      const ag = selectedAgent();
      const g = ag ? grantForAgent(ag.id) : null;
      if (g && g.active && Number.isFinite(g.expiresMs) && g.expiresMs > now + 10000) {
        const d = new Date(g.expiresMs);
        return {
          valid: true,
          date: d,
          iso: d.toISOString(),
          msRemaining: g.expiresMs - now,
          longLived: (g.expiresMs - now) > LONG_GRANT_MS,
          error: ''
        };
      }
      return { valid: false, date: null, iso: '', msRemaining: 0, longLived: false, error: 'Current expiration has passed; pick a new future expiration.' };
    }

    if (state.draftExpiryPreset === 'custom') {
      const parsed = parseDateTimeLocal(state.draftCustomExpiry);
      if (!parsed) {
        return { valid: false, date: null, iso: '', msRemaining: 0, longLived: false, error: 'Choose a valid future expiration date and time.' };
      }
      const msRemaining = parsed.valueOf() - now;
      if (msRemaining <= 30 * 1000) {
        return { valid: false, date: parsed, iso: '', msRemaining, longLived: false, error: 'Expiration must be in the future.' };
      }
      return {
        valid: true,
        date: parsed,
        iso: parsed.toISOString(),
        msRemaining,
        longLived: msRemaining > LONG_GRANT_MS,
        error: ''
      };
    }

    const preset = EXPIRY_PRESETS.find(p => p.id === state.draftExpiryPreset) || EXPIRY_PRESETS[2];
    const d = new Date(now + preset.ms);
    return {
      valid: true,
      date: d,
      iso: d.toISOString(),
      msRemaining: preset.ms,
      longLived: preset.ms > LONG_GRANT_MS,
      error: ''
    };
  }

  function orderedSelectedOperations() {
    const selected = [];
    for (const op of state.operations) {
      if (state.draftOps.has(op)) selected.push(op);
    }
    return selected;
  }

  // ---------- Remote API Calls (strict /api/mandates payload contracts) ----------

  async function callMandates(payload) {
    if (typeof state.callFn !== 'function') {
      throw new Error('Mandates API handler is unavailable.');
    }
    return await state.callFn(payload);
  }

  function applyListResponse(res) {
    if (Array.isArray(res?.agents)) state.agents = res.agents.map(normalizeAgent).filter(Boolean);
    if (res?.metadata) state.metadata = res.metadata;
    if (Array.isArray(res?.items)) {
      const grouped = new Map();
      for (const row of res.items.filter(r => !r.revoked_at && Date.parse(r.expires_at) > Date.now())) {
        const group = grouped.get(row.agent_id) || { ...row, operations: [] };
        group.operations.push(row.operation);
        if (Date.parse(row.expires_at) < Date.parse(group.expires_at)) group.expires_at = row.expires_at;
        grouped.set(row.agent_id, group);
      }
      res = { operations: res.available_operations, grants: Array.from(grouped.values()) };
    }
    const ops = Array.isArray(res?.operations)
      ? [...new Set(res.operations.map(o => String(o || '').trim()).filter(Boolean))]
      : [];
    const grants = Array.isArray(res?.grants)
      ? res.grants.map(normalizeGrant).filter(Boolean)
      : [];
    state.operations = ops;
    state.grants = grants;
    state.grantsLoaded = true;
    state.grantsError = '';

    const all = allInspectableAgents();
    if (!state.selectedAgentId || !all.some(a => a.id === state.selectedAgentId)) {
      state.selectedAgentId = all[0]?.id || '';
    }
    resetDraftForAgent(state.selectedAgentId);
  }

  async function loadMandates() {
    if (!state.isOpen || state.grantsLoading || state.busyAction) return;
    const epoch = sessionEpoch;
    state.grantsLoading = true;
    state.grantsError = '';
    renderAllDynamic();
    try {
      // Exact contract: { action: 'list' } with NO other fields.
      const res = await callMandates({ action: 'list' });
      if (epoch !== sessionEpoch || !state.isOpen) return;
      if (!res || typeof res !== 'object') {
        throw new Error('Unexpected response from mandates API.');
      }
      applyListResponse(res);
    } catch (err) {
      if (epoch !== sessionEpoch || !state.isOpen) return;
      state.grantsError = err?.message || 'Could not load workspace permission grants.';
    } finally {
      if (epoch === sessionEpoch && state.isOpen) {
        state.grantsLoading = false;
        renderAllDynamic();
      }
    }
  }

  async function submitGrant() {
    if (!state.isOpen || state.busyAction || !state.isOwner || !state.subscriptionActive) return;
    const ag = selectedAgent();
    if (!ag) return;

    const ops = orderedSelectedOperations();
    if (!ops.length) {
      state.formError = 'Select at least one operation before granting access.';
      renderFormStatus();
      return;
    }

    const expiry = computeDraftExpiry();
    if (!expiry.valid || !expiry.iso) {
      state.formError = expiry.error || 'Choose a valid future expiration.';
      renderFormStatus();
      return;
    }

    const epoch = sessionEpoch;
    state.busyAction = 'grant:' + ag.id;
    state.formError = '';
    state.banner = null;
    renderBanner();
    renderOperationsList();
    renderExpiryControls();
    renderFormStatus();
    if (refs.refreshBtn) refs.refreshBtn.disabled = true;

    try {
      // Replace the full selected set atomically, including any deselections.
      const res = await callMandates({
        action: 'replace',
        agent_id: ag.id,
        operations: ops,
        expires_at: expiry.iso
      });
      if (epoch !== sessionEpoch || !state.isOpen) return;

      if (res && Array.isArray(res.grants)) {
        if (Array.isArray(res.operations)) {
          applyListResponse(res);
        } else {
          applyListResponse({ operations: state.operations, grants: res.grants });
        }
      } else {
        // Refresh authoritative state via list (no other fields).
        const listed = await callMandates({ action: 'list' });
        if (epoch !== sessionEpoch || !state.isOpen) return;
        applyListResponse(listed);
      }

      state.banner = {
        tone: 'good',
        text: 'Granted ' + ops.length + ' scoped operation' + (ops.length === 1 ? '' : 's') +
          ' to ' + ag.displayName + ' until ' + fmtDateTime(expiry.iso) + '.'
      };
      if (typeof state.onChangeCb === 'function') {
        try {
          state.onChangeCb({ action: 'grant', agentId: ag.id, workspaceId: state.workspaceId });
        } catch {}
      }
    } catch (err) {
      if (epoch !== sessionEpoch || !state.isOpen) return;
      state.formError = err?.message || 'Could not grant scoped permissions.';
      state.banner = { tone: 'err', text: state.formError };
    } finally {
      if (epoch === sessionEpoch && state.isOpen) {
        state.busyAction = '';
        if (refs.refreshBtn) refs.refreshBtn.disabled = false;
        renderAllDynamic();
      }
    }
  }

  async function submitRevoke(agentId) {
    if (!state.isOpen || state.busyAction || !state.isOwner || !agentId) return;
    const ag = allInspectableAgents().find(a => a.id === agentId);
    const label = ag ? ag.displayName : shortId(agentId);
    const epoch = sessionEpoch;
    state.busyAction = 'revoke:' + agentId;
    state.confirmRevokeAgentId = '';
    state.formError = '';
    state.banner = null;
    renderAllDynamic();

    try {
      // Exact contract: { action: 'revoke', agent_id }
      const res = await callMandates({ action: 'revoke', agent_id: agentId });
      if (epoch !== sessionEpoch || !state.isOpen) return;

      if (res && Array.isArray(res.grants)) {
        applyListResponse({
          operations: Array.isArray(res.operations) ? res.operations : state.operations,
          grants: res.grants
        });
      } else {
        const listed = await callMandates({ action: 'list' });
        if (epoch !== sessionEpoch || !state.isOpen) return;
        applyListResponse(listed);
      }

      state.banner = {
        tone: 'good',
        text: 'Revoked scoped permission grant for ' + label + '.'
      };
      if (typeof state.onChangeCb === 'function') {
        try {
          state.onChangeCb({ action: 'revoke', agentId, workspaceId: state.workspaceId });
        } catch {}
      }
    } catch (err) {
      if (epoch !== sessionEpoch || !state.isOpen) return;
      state.banner = { tone: 'err', text: err?.message || 'Could not revoke grant.' };
    } finally {
      if (epoch === sessionEpoch && state.isOpen) {
        state.busyAction = '';
        renderAllDynamic();
      }
    }
  }

  // ---------- Optional Separate OAuth Connections Contract ----------

  async function loadOAuthConnections() {
    if (!state.isOpen || !state.oauthAdapter?.list || state.oauth.loading || state.busyAction) return;
    const epoch = sessionEpoch;
    state.oauth.loading = true;
    state.oauth.error = '';
    renderOAuthList();
    try {
      const res = await state.oauthAdapter.list();
      if (epoch !== sessionEpoch || !state.isOpen) return;
      const rawItems = Array.isArray(res)
        ? res
        : (Array.isArray(res?.connections) ? res.connections : (Array.isArray(res?.items) ? res.items : []));
      state.oauth.connections = rawItems.map(normalizeOAuthConnection).filter(Boolean);
      state.oauth.loaded = true;
    } catch (err) {
      if (epoch !== sessionEpoch || !state.isOpen) return;
      state.oauth.error = err?.message || 'Could not load OAuth connections.';
    } finally {
      if (epoch === sessionEpoch && state.isOpen) {
        state.oauth.loading = false;
        renderTabs();
        renderOAuthList();
      }
    }
  }

  async function revokeOAuthConnection(conn) {
    if (!state.isOpen || !state.isOwner || state.busyAction || !state.oauthAdapter?.revoke || !conn) return;
    const epoch = sessionEpoch;
    state.busyAction = 'oauth_revoke:' + conn.id;
    state.oauth.confirmRevokeId = '';
    state.banner = null;
    renderBanner();
    renderOAuthList();
    try {
      await state.oauthAdapter.revoke(conn.id, conn);
      if (epoch !== sessionEpoch || !state.isOpen) return;
      if (state.oauthAdapter.list) {
        const res = await state.oauthAdapter.list();
        if (epoch !== sessionEpoch || !state.isOpen) return;
        const rawItems = Array.isArray(res)
          ? res
          : (Array.isArray(res?.connections) ? res.connections : (Array.isArray(res?.items) ? res.items : []));
        state.oauth.connections = rawItems.map(normalizeOAuthConnection).filter(Boolean);
        state.oauth.loaded = true;
      } else {
        state.oauth.connections = state.oauth.connections.map(c => (
          c.id === conn.id ? { ...c, revoked: true, active: false, revokedAt: new Date().toISOString() } : c
        ));
      }
      state.banner = { tone: 'good', text: 'Revoked OAuth connection for ' + conn.clientName + '.' };
    } catch (err) {
      if (epoch !== sessionEpoch || !state.isOpen) return;
      state.banner = { tone: 'err', text: err?.message || 'Could not revoke OAuth connection.' };
    } finally {
      if (epoch === sessionEpoch && state.isOpen) {
        state.busyAction = '';
        renderBanner();
        renderTabs();
        renderOAuthList();
      }
    }
  }

  // ---------- Keyboard & Focus Management ----------

  function onDocumentKeydown(e) {
    if (!state.isOpen) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      closeInternal(true);
      return;
    }
    if (e.key === 'Tab') {
      const sheet = refs.sheet;
      if (!sheet) return;
      const focusables = [...sheet.querySelectorAll(
        'a[href],button:not([disabled]),input:not([disabled]):not([type="hidden"]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])'
      )].filter(node => !node.closest('[hidden]') && (node.offsetParent !== null || node.getClientRects().length > 0));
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

  function selectTab(tabId, focusTab) {
    if (tabId !== 'grants' && (tabId !== 'oauth' || !state.oauthAdapter)) return;
    state.activeTab = tabId;
    renderTabs();
    if (refs.grantsPanel) refs.grantsPanel.hidden = tabId !== 'grants';
    if (refs.oauthPanel) refs.oauthPanel.hidden = tabId !== 'oauth';
    if (focusTab) {
      const targetBtn = tabId === 'grants' ? refs.grantsTabBtn : refs.oauthTabBtn;
      if (targetBtn) targetBtn.focus({ preventScroll: true });
    }
    if (tabId === 'oauth' && !state.oauth.loaded && !state.oauth.loading) {
      loadOAuthConnections();
    }
  }

  // ---------- Targeted UI Renderers ----------

  function renderBanner() {
    if (!refs.bannerSlot) return;
    refs.bannerSlot.replaceChildren();
    if (!state.banner || !state.banner.text) return;
    const isErr = state.banner.tone === 'err';
    const isWarn = state.banner.tone === 'warn';
    const box = el(
      'div',
      {
        cls: 'cm-banner' + (isErr ? ' err' : (isWarn ? ' warn' : '')),
        attrs: {
          role: isErr ? 'alert' : 'status',
          'aria-live': isErr ? 'assertive' : 'polite'
        }
      },
      el(
        'div',
        { cls: 'cm-banner-main' },
        svgIcon(isErr || isWarn ? 'alert' : 'check'),
        el('span', { text: state.banner.text })
      ),
      el(
        'button',
        {
          type: 'button',
          cls: 'cm-iconbtn',
          attrs: { 'aria-label': 'Dismiss notification' },
          on: {
            click: () => {
              state.banner = null;
              renderBanner();
            }
          }
        },
        svgIcon('close')
      )
    );
    refs.bannerSlot.appendChild(box);
  }

  function renderTabs() {
    if (!refs.tabsBar) return;
    const activeGrants = state.grants.filter(g => g.active).length;
    if (refs.grantsTabBtn) {
      const sel = state.activeTab === 'grants';
      refs.grantsTabBtn.setAttribute('aria-selected', sel ? 'true' : 'false');
      refs.grantsTabBtn.tabIndex = sel ? 0 : -1;
    }
    if (refs.grantsCountPill) {
      refs.grantsCountPill.textContent = String(activeGrants);
      refs.grantsCountPill.hidden = !state.grantsLoaded || activeGrants === 0;
    }
    if (refs.oauthTabBtn) {
      const sel = state.activeTab === 'oauth';
      refs.oauthTabBtn.setAttribute('aria-selected', sel ? 'true' : 'false');
      refs.oauthTabBtn.tabIndex = sel ? 0 : -1;
    }
    if (refs.oauthCountPill) {
      const activeOAuth = state.oauth.connections.filter(c => c.active).length;
      refs.oauthCountPill.textContent = String(activeOAuth);
      refs.oauthCountPill.hidden = !state.oauth.loaded || activeOAuth === 0;
    }
  }

  function renderFooter() {
    if (!refs.footerSummary) return;
    const all = allInspectableAgents();
    const activeCount = state.grants.filter(g => g.active).length;
    const linkedCount = all.filter(a => a.isLinked).length;
    const parts = [
      all.length + ' agent' + (all.length === 1 ? '' : 's'),
      activeCount + ' active grant' + (activeCount === 1 ? '' : 's')
    ];
    if (linkedCount > 0) {
      parts.push(linkedCount + ' linked');
    }
    if (state.grantsLoaded) {
      parts.push(state.operations.length + ' operation' + (state.operations.length === 1 ? '' : 's'));
    }
    refs.footerSummary.textContent = parts.join(' · ');
  }

  function renderAgentFilterPills() {
    if (!refs.agentFilterPills) return;
    refs.agentFilterPills.replaceChildren();
    const all = allInspectableAgents();
    const counts = {
      all: all.length,
      granted: all.filter(a => Boolean(grantForAgent(a.id)?.active)).length,
      linked: all.filter(a => a.isLinked).length,
      disabled: all.filter(a => !a.enabled).length
    };
    const filters = [
      { id: 'all', label: 'All (' + counts.all + ')' },
      { id: 'granted', label: 'Granted (' + counts.granted + ')' },
      { id: 'linked', label: 'Linked (' + counts.linked + ')' },
      { id: 'disabled', label: 'Disabled (' + counts.disabled + ')' }
    ];
    for (const f of filters) {
      const btn = el(
        'button',
        {
          type: 'button',
          cls: 'cm-pill',
          text: f.label,
          attrs: { 'aria-pressed': state.agentFilter === f.id ? 'true' : 'false' },
          on: {
            click: () => {
              state.agentFilter = f.id;
              renderAgentFilterPills();
              renderAgentList();
            }
          }
        }
      );
      refs.agentFilterPills.appendChild(btn);
    }
  }

  function renderAgentList() {
    if (!refs.agentList) return;
    refs.agentList.replaceChildren();

    const all = allInspectableAgents();
    const q = state.agentQuery.trim().toLowerCase();
    const filtered = all.filter(ag => {
      const g = grantForAgent(ag.id);
      if (state.agentFilter === 'granted' && !(g && g.active)) return false;
      if (state.agentFilter === 'linked' && !ag.isLinked) return false;
      if (state.agentFilter === 'disabled' && ag.enabled) return false;
      if (q) {
        const hay = [ag.name, ag.displayName, ag.id, ag.sourceWorkspace].join(' ').toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    if (!filtered.length) {
      refs.agentList.appendChild(
        el(
          'div',
          { cls: 'cm-empty' },
          el('strong', { text: all.length ? 'No matching agents' : 'No agents in workspace' }),
          all.length
            ? 'Adjust the search query or filter pills.'
            : 'Register or link an agent in this workspace to manage scoped grants.'
        )
      );
      return;
    }

    for (const ag of filtered) {
      const g = grantForAgent(ag.id);
      const isSelected = ag.id === state.selectedAgentId;
      const avatarCls = 'cm-avatar' + (!ag.enabled ? ' disabled' : (ag.isLinked ? ' linked' : ''));
      const subText = ag.isLinked
        ? (ag.sourceWorkspace ? 'Linked from ' + ag.sourceWorkspace : 'Linked workspace agent')
        : (ag.unlisted ? 'Unlisted in console snapshot' : shortId(ag.id));

      const badges = [];
      if (g && g.active) {
        const soon = Number.isFinite(g.expiresMs) && (g.expiresMs - Date.now()) <= EXPIRING_SOON_MS;
        badges.push(makeChip(
          g.operations.length + ' scope' + (g.operations.length === 1 ? '' : 's') + (soon ? ' · Expiring' : ''),
          soon ? 'warn' : 'good',
          true
        ));
      } else if (g && g.expired) {
        badges.push(makeChip('Expired', 'warn', false));
      } else {
        badges.push(makeChip('No grant', 'muted', false));
      }
      if (ag.isLinked) {
        badges.push(makeChip('Linked', 'linked', false));
      }
      if (!ag.enabled) {
        badges.push(makeChip('Disabled', 'stop', false));
      }

      const btn = el(
        'button',
        {
          type: 'button',
          cls: 'cm-agent-item',
          attrs: {
            'aria-current': isSelected ? 'true' : 'false',
            'data-cm-agent-id': ag.id
          },
          on: {
            click: () => {
              if (state.busyAction) return;
              if (state.selectedAgentId !== ag.id) {
                state.selectedAgentId = ag.id;
                resetDraftForAgent(ag.id);
              }
              state.mobileViewingDetail = true;
              if (refs.split) refs.split.classList.add('is-detail');
              renderAgentList();
              renderDetail();
            }
          }
        },
        el(
          'div',
          { cls: 'cm-agent-top' },
          el('span', { cls: avatarCls }, svgIcon(ag.isLinked ? 'link' : 'bot')),
          el(
            'div',
            { cls: 'cm-agent-name' },
            el('strong', { text: ag.displayName }),
            el('small', { text: subText })
          )
        ),
        el('div', { cls: 'cm-agent-badges' }, badges)
      );
      refs.agentList.appendChild(btn);
    }
  }

  // ---------- Detail Pane: Agent Inspection + Active Grant + Grant Form ----------

  function renderDetail() {
    if (!refs.detail) return;
    refs.detail.replaceChildren();
    refs.opsList = null;
    refs.opRiskPills = null;
    refs.opsCount = null;
    refs.clearOpsBtn = null;
    refs.resetOpsBtn = null;
    refs.expiryReadout = null;
    refs.expiryPresets = null;
    refs.customExpiryWrap = null;
    refs.customExpiryInput = null;
    refs.previewBox = null;
    refs.formErr = null;
    refs.submitBtn = null;

    const backBtn = el(
      'button',
      {
        type: 'button',
        cls: 'cm-btn sm ghost cm-mobile-back',
        on: {
          click: () => {
            state.mobileViewingDetail = false;
            if (refs.split) refs.split.classList.remove('is-detail');
          }
        }
      },
      svgIcon('back', 'sm'),
      'All agents'
    );
    refs.detail.appendChild(backBtn);

    if (state.grantsLoading && !state.grantsLoaded) {
      refs.detail.appendChild(
        el(
          'div',
          { cls: 'cm-card' },
          el(
            'div',
            { cls: 'cm-empty', attrs: { role: 'status', 'aria-live': 'polite' } },
            el('strong', { text: 'Loading workspace grants…' }),
            'Fetching available operations and active agent grants for this workspace.'
          )
        )
      );
      return;
    }

    if (state.grantsError && !state.grantsLoaded) {
      refs.detail.appendChild(
        el(
          'div',
          { cls: 'cm-card' },
          el(
            'div',
            { cls: 'cm-empty', attrs: { role: 'alert' } },
            el('strong', { text: 'Could not load scoped permission grants' }),
            state.grantsError,
            el(
              'div',
              { cls: 'cm-empty-actions' },
              el(
                'button',
                {
                  type: 'button',
                  cls: 'cm-btn sm pri',
                  text: 'Try again',
                  on: { click: () => loadMandates() }
                }
              )
            )
          )
        )
      );
      return;
    }

    const ag = selectedAgent();
    if (!ag) {
      const hasAnyAgents = allInspectableAgents().length > 0;
      if (!hasAnyAgents) {
        refs.detail.appendChild(buildZeroAgentGuideCard());
        return;
      }
      refs.detail.appendChild(
        el(
          'div',
          { cls: 'cm-card' },
          el(
            'div',
            { cls: 'cm-empty' },
            el('strong', { text: 'Select an agent to inspect' }),
            'Choose an agent from the workspace directory to inspect its status, linked workspace origin, and scoped permission grants.'
          )
        )
      );
      return;
    }

    refs.detail.appendChild(buildAgentInspectionCard(ag));
    refs.detail.appendChild(buildCurrentGrantCard(ag));
    refs.detail.appendChild(buildGrantEditorCard(ag));

    renderOperationsList();
    renderExpiryControls();
    renderScopePreview();
    renderFormStatus();
  }

  function copyWithBanner(text, label) {
    const epoch = sessionEpoch;
    copyText(text).then(ok => {
      if (epoch !== sessionEpoch || !state.isOpen) return;
      state.banner = {
        tone: ok ? 'good' : 'err',
        text: ok ? label + ' copied to clipboard.' : 'Could not copy automatically; select and copy manually.'
      };
      renderBanner();
    });
  }

  function buildMcpConnectionDetails(ag) {
    const endpoint = safeMcpEndpoint(state.mcpUrl);
    const wsId = state.workspaceId || '';
    const details = el(
      'details',
      { cls: 'cm-details' },
      el('summary', { text: 'MCP connection & workspace scope reference' }),
      el(
        'div',
        { cls: 'cm-details-body' },
        el(
          'div',
          { cls: 'cm-kv-grid' },
          el(
            'div',
            { cls: 'cm-kv' },
            el('small', { text: 'Streamable HTTP MCP endpoint' }),
            el('code', { cls: 'cm-mono', text: endpoint }),
            el(
              'button',
              {
                type: 'button',
                cls: 'cm-btn sm ghost',
                on: { click: () => copyWithBanner(endpoint, 'MCP endpoint URL') }
              },
              svgIcon('copy', 'sm'),
              'Copy URL'
            )
          ),
          wsId
            ? el(
                'div',
                { cls: 'cm-kv' },
                el('small', { text: 'Workspace ID (pass on every tool call)' }),
                el('code', { cls: 'cm-mono', text: wsId }),
                el(
                  'button',
                  {
                    type: 'button',
                    cls: 'cm-btn sm ghost',
                    on: { click: () => copyWithBanner(wsId, 'Workspace ID') }
                  },
                  svgIcon('copy', 'sm'),
                  'Copy ID'
                )
              )
            : null
        ),
        el('p', {
          cls: 'cm-details-note',
          text: (ag && ag.isLinked
            ? 'Linked agents authenticate with their home token and pass this workspace_id on every MCP call. '
            : 'Authenticate over Streamable HTTP using a Bearer agent token or OAuth 2.1 (S256 PKCE), then call capabilities first. ') +
            'Scoped grants issued here expire automatically and never bypass disabled-by-default outbound delivery locks.'
        })
      )
    );
    return details;
  }

  function buildZeroAgentGuideCard() {
    const canOpenCreate = typeof state.onCreateAgentCb === 'function' || typeof window.cometTenants?.open === 'function';
    const endpoint = safeMcpEndpoint(state.mcpUrl);
    const actions = [];
    if (canOpenCreate) {
      actions.push(
        el(
          'button',
          {
            type: 'button',
            cls: 'cm-btn sm pri',
            attrs: { 'data-cm-action': 'create-agent-guide' },
            on: {
              click: () => {
                const cb = state.onCreateAgentCb;
                closeInternal(false);
                if (typeof cb === 'function') {
                  try { cb(); } catch {}
                } else if (typeof window.cometTenants?.open === 'function') {
                  window.cometTenants.open('access');
                }
              }
            }
          },
          svgIcon('key', 'sm'),
          'Create agent in Team & Access'
        )
      );
    }
    actions.push(
      el(
        'button',
        {
          type: 'button',
          cls: 'cm-btn sm',
          on: { click: () => copyWithBanner(endpoint, 'MCP endpoint URL') }
        },
        svgIcon('copy', 'sm'),
        'Copy MCP endpoint'
      )
    );

    return el(
      'section',
      { cls: 'cm-card cm-guide-card', attrs: { 'aria-label': 'Connect your first MCP agent' } },
      el(
        'div',
        { cls: 'cm-card-pad' },
        makeChip('First workspace step', 'good', true),
        el('h3', { cls: 'cm-guide-title', text: 'Connect an external MCP agent to manage scoped permissions' }),
        el('p', {
          cls: 'cm-guide-desc',
          text: 'Harksome hosts no models. Provision an agent credential in this workspace (or link an agency agent), connect over Streamable HTTP, then return here to grant time-bound operations.'
        }),
        el(
          'ol',
          { cls: 'cm-guide-steps' },
          el('li', { text: 'Create a one-time agent token under Workspace settings → Team & Access (starts read-only, messaging blocked).' }),
          el('li', { text: 'Point Claude, Codex, Cursor, or another MCP client at ' + endpoint + ' and pass workspace_id on each tool call.' }),
          el('li', { text: 'Grant only the specific operations and short expiration needed for your rehearsal or workflow.' })
        ),
        el('div', { cls: 'cm-guide-actions' }, actions)
      )
    );
  }

  function buildAgentInspectionCard(ag) {
    const avatarCls = 'cm-avatar' + (!ag.enabled ? ' disabled' : (ag.isLinked ? ' linked' : ''));
    const chips = [
      makeChip(ag.enabled ? 'Enabled' : 'Disabled', ag.enabled ? 'good' : 'stop', true),
      makeChip(ag.isLinked ? 'Linked agent' : 'Workspace agent', ag.isLinked ? 'linked' : '', false)
    ];
    if (ag.unlisted) {
      chips.push(makeChip('Unlisted in snapshot', 'warn', false));
    }

    const facts = [
      { label: 'Agent ID', value: ag.id, mono: true },
      { label: 'Workspace scope', value: state.workspaceName || state.workspaceId || 'Current workspace', mono: !state.workspaceName }
    ];
    if (ag.isLinked) {
      facts.push({
        label: 'Linked origin',
        value: ag.sourceWorkspace || 'Another workspace in this organization',
        mono: false
      });
    }
    if (ag.canWrite !== null) {
      facts.push({ label: 'Record writes', value: ag.canWrite ? 'Enabled' : 'Off', mono: false });
    }
    if (ag.sendMode) {
      facts.push({ label: 'Messaging policy', value: humanizeToken(ag.sendMode), mono: false });
    }
    if (ag.autonomyMode) {
      facts.push({ label: 'Autonomy mode', value: humanizeToken(ag.autonomyMode), mono: false });
    }
    if (ag.lastActiveAt) {
      facts.push({ label: 'Last active', value: fmtDateTime(ag.lastActiveAt), mono: false });
    }
    if (ag.administeredBy && ag.administeredBy.length) {
      const names = ag.administeredBy.map(id => {
        const found = state.agents.find(a => a.id === id);
        return found ? found.displayName : shortId(id);
      });
      facts.push({ label: 'Administered by', value: names.join(', '), mono: false });
    }
    if (ag.administers && ag.administers.length) {
      const names = ag.administers.map(id => {
        const found = state.agents.find(a => a.id === id);
        return found ? found.displayName : shortId(id);
      });
      facts.push({ label: 'Administers', value: names.join(', '), mono: false });
    }

    const notices = [];
    if (ag.isLinked) {
      notices.push(
        el(
          'div',
          { cls: 'cm-notice info' },
          svgIcon('link'),
          el(
            'div',
            { cls: 'cm-notice-body' },
            el('strong', { text: 'Linked agent boundary: ' }),
            ag.sourceWorkspace
              ? 'Linked from "' + ag.sourceWorkspace + '". Scoped grants issued here apply strictly inside this workspace and never expand permissions in the source or sibling workspaces.'
              : 'This target actor is linked from another workspace. Scoped grants issued here apply strictly inside this workspace and never cross workspace boundaries.'
          )
        )
      );
    }
    if (!ag.enabled) {
      notices.push(
        el(
          'div',
          { cls: 'cm-notice' },
          svgIcon('alert'),
          el(
            'div',
            { cls: 'cm-notice-body' },
            el('strong', { text: 'Agent access is disabled: ' }),
            'Disabled agents cannot call MCP tools. Any grant recorded here remains inactive until a workspace owner re-enables the agent.'
          )
        )
      );
    }

    const pad = el('div', { cls: 'cm-card-pad' },
      el(
        'div',
        { cls: 'cm-inspect-head' },
        el(
          'div',
          { cls: 'cm-inspect-id' },
          el('span', { cls: avatarCls }, svgIcon(ag.isLinked ? 'link' : 'bot', 'lg')),
          el(
            'div',
            { cls: 'cm-inspect-title' },
            el('h3', { text: ag.displayName }),
            el('div', { cls: 'cm-inspect-meta' }, chips)
          )
        )
      ),
      el(
        'div',
        { cls: 'cm-facts' },
        facts.map(f => el(
          'div',
          { cls: 'cm-fact' },
          el('small', { text: f.label }),
          el('strong', { cls: f.mono ? 'cm-mono' : '', text: f.value })
        ))
      ),
      notices.length ? el('div', { cls: 'cm-inspect-notices' }, notices) : null,
      buildMcpConnectionDetails(ag)
    );
    const card = el('section', { cls: 'cm-card', attrs: { 'aria-label': 'Agent inspection' } }, pad);
    return card;
  }

  function buildCurrentGrantCard(ag) {
    const grant = grantForAgent(ag.id);
    const card = el('section', { cls: 'cm-card', attrs: { 'aria-label': 'Active scoped permission grant' } });

    if (!grant) {
      card.appendChild(
        el(
          'div',
          { cls: 'cm-card-head' },
          el(
            'div',
            {},
            el('h3', { text: 'Current scoped grant' }),
            el('p', { text: 'No active scoped permission grant exists for this agent in this workspace.' })
          ),
          makeChip('None active', 'muted', false)
        )
      );
      return card;
    }

    const isRevoking = state.busyAction === 'revoke:' + ag.id;
    const confirmOpen = state.confirmRevokeAgentId === ag.id;
    const now = Date.now();
    const soon = grant.active && Number.isFinite(grant.expiresMs) && (grant.expiresMs - now) <= EXPIRING_SOON_MS;
    const statusChip = grant.active
      ? makeChip(soon ? 'Active · Expiring soon' : 'Active grant', soon ? 'warn' : 'good', true)
      : (grant.revoked ? makeChip('Revoked', 'muted', false) : makeChip('Expired', 'warn', false));

    const headerActions = [];
    headerActions.push(statusChip);
    if (state.isOwner && !grant.revoked) {
      headerActions.push(
        el(
          'button',
          {
            type: 'button',
            cls: 'cm-btn sm danger',
            text: isRevoking ? 'Revoking…' : (grant.active ? 'Revoke grant' : 'Clear expired grant'),
            disabled: Boolean(state.busyAction) || confirmOpen,
            attrs: { 'data-cm-action': 'start-revoke' },
            on: {
              click: () => {
                state.confirmRevokeAgentId = ag.id;
                renderDetail();
                const confirmBtn = refs.detail?.querySelector('[data-cm-action="confirm-revoke"]');
                if (confirmBtn) confirmBtn.focus({ preventScroll: true });
              }
            }
          }
        )
      );
    }

    card.appendChild(
      el(
        'div',
        { cls: 'cm-card-head' },
        el(
          'div',
          {},
          el('h3', { text: grant.active ? 'Current active grant' : 'Previous scoped grant' }),
          el('p', {
            text: grant.active
              ? grant.operations.length + ' scoped operation' + (grant.operations.length === 1 ? '' : 's') + ' currently authorized for this workspace.'
              : 'This grant is no longer active. Expired scopes are never prechecked for new grants.'
          })
        ),
        el('div', { cls: 'cm-form-actions' }, headerActions)
      )
    );

    const pad = el('div', { cls: 'cm-card-pad' });

    const scopeTags = el('div', { cls: 'cm-scope-tags' });
    const grantableSet = new Set(state.operations);
    for (const op of grant.operations) {
      const info = classifyOperation(op);
      const deprecated = state.grantsLoaded && !grantableSet.has(op);
      scopeTags.appendChild(makeChip(
        deprecated ? op + ' (unavailable)' : op,
        deprecated ? 'muted' : riskChipTone(info.risk),
        false
      ));
    }
    pad.appendChild(scopeTags);

    const metaItems = [];
    if (grant.expires_at) {
      const rel = Number.isFinite(grant.expiresMs)
        ? (grant.expiresMs > now
            ? 'in ' + fmtDurationMs(grant.expiresMs - now)
            : fmtDurationMs(now - grant.expiresMs) + ' ago')
        : '';
      metaItems.push(
        el(
          'span',
          { cls: 'cm-grant-meta-item' },
          svgIcon('clock', 'sm'),
          (grant.expired ? 'Expired ' : 'Expires ') + fmtDateTime(grant.expires_at) +
            (rel ? ' (' + rel + ')' : '')
        )
      );
      metaItems.push(
        el('span', { cls: 'cm-grant-meta-item cm-mono', text: grant.expires_at })
      );
    }
    if (grant.grantedBy) {
      metaItems.push(el('span', { cls: 'cm-grant-meta-item', text: 'Granted by ' + grant.grantedBy }));
    }
    pad.appendChild(el('div', { cls: 'cm-grant-meta' }, metaItems));

    if (confirmOpen && state.isOwner) {
      const confirmBox = el(
        'div',
        { cls: 'cm-revoke-confirm', attrs: { role: 'alert' } },
        el(
          'div',
          { cls: 'cm-notice-body' },
          el('strong', {
            text: 'Confirm revocation for ' + ag.displayName + ': '
          }),
          'Immediately revokes ' + grant.operations.length + ' scoped operation' +
            (grant.operations.length === 1 ? '' : 's') + ' (' + grant.operations.join(', ') + ')' +
            ' in ' + (state.workspaceName || state.workspaceId || 'this workspace') +
            '. Future calls requiring these scopes will be rejected.'
        ),
        el(
          'div',
          { cls: 'cm-revoke-actions' },
          el(
            'button',
            {
              type: 'button',
              cls: 'cm-btn sm',
              text: 'Cancel',
              disabled: Boolean(state.busyAction),
              on: {
                click: () => {
                  state.confirmRevokeAgentId = '';
                  renderDetail();
                }
              }
            }
          ),
          el(
            'button',
            {
              type: 'button',
              cls: 'cm-btn sm pri-danger',
              text: isRevoking ? 'Revoking…' : 'Confirm revoke',
              disabled: Boolean(state.busyAction),
              attrs: { 'data-cm-action': 'confirm-revoke' },
              on: { click: () => submitRevoke(ag.id) }
            }
          )
        )
      );
      pad.appendChild(confirmBox);
    }

    card.appendChild(pad);
    return card;
  }

  function buildGrantEditorCard(ag) {
    const activeGrant = grantForAgent(ag.id);
    const hasActive = Boolean(activeGrant && activeGrant.active);

    const card = el('section', { cls: 'cm-card', attrs: { 'aria-label': 'Configure scoped permissions' } });
    card.appendChild(
      el(
        'div',
        { cls: 'cm-card-head' },
        el(
          'div',
          {},
          el('h3', { text: hasActive ? 'Edit permissions' : 'Grant permissions' }),
          el('p', {
            text: hasActive
              ? 'Uncheck a permission to remove it when you save.'
              : 'Choose what this agent can do and when access expires.'
          })
        ),
        makeChip('Owner grants only', state.isOwner ? '' : 'warn', false)
      )
    );

    const pad = el('div', { cls: 'cm-card-pad' });

    if (!state.isOwner) {
      pad.appendChild(
        el(
          'div',
          { cls: 'cm-notice', attrs: { role: 'status' } },
          svgIcon('lock'),
          el(
            'div',
            { cls: 'cm-notice-body' },
            el('strong', { text: 'Owner grants only: ' }),
            'Only a workspace owner can issue, modify, or revoke scoped agent grants. You can inspect current grants and linked agents above.'
          )
        )
      );
    } else if (!state.subscriptionActive) {
      const canBilling = typeof state.onOpenBillingCb === 'function' || typeof window.cometTenants?.open === 'function';
      pad.appendChild(
        el(
          'div',
          { cls: 'cm-notice danger', attrs: { role: 'alert' } },
          svgIcon('alert'),
          el(
            'div',
            { cls: 'cm-notice-body' },
            el('strong', { text: 'Subscription inactive: ' }),
            'Granting new scoped operations requires an active trial or plan. Revoking active grants and OAuth connections remains available as a safety control.'
          ),
          canBilling
            ? el('button', {
                type: 'button',
                cls: 'cm-btn sm',
                text: 'Plan & Billing',
                attrs: { 'data-cm-action': 'open-billing' },
                on: {
                  click: () => {
                    const cb = state.onOpenBillingCb;
                    closeInternal(false);
                    if (typeof cb === 'function') {
                      try { cb(); } catch {}
                    } else if (typeof window.cometTenants?.open === 'function') {
                      window.cometTenants.open('billing');
                    }
                  }
                }
              })
            : null
        )
      );
    }

    if (!state.operations.length) {
      pad.appendChild(
        el(
          'div',
          { cls: 'cm-empty' },
          el('strong', { text: 'No grantable operations available' }),
          'The server did not return any grantable operations for this workspace.'
        )
      );
      card.appendChild(pad);
      return card;
    }

    const form = el('form', {
      attrs: { novalidate: '' },
      on: {
        submit: e => {
          e.preventDefault();
          submitGrant();
        }
      }
    });

    // Search + selection controls bar (NEVER includes a "Select all" button)
    const opSearch = el('input', {
      id: 'cmOpSearch',
      type: 'search',
      cls: 'cm-input',
      value: state.opQuery,
      placeholder: 'Filter operations by name or risk…',
      attrs: { 'aria-label': 'Filter available operations', autocomplete: 'off' },
      on: {
        input: e => {
          state.opQuery = e.target.value;
          renderOperationsList();
        }
      }
    });

    const opsCount = el('span', { cls: 'cm-ops-count', attrs: { 'aria-live': 'polite' } });
    const clearBtn = el('button', {
      type: 'button',
      cls: 'cm-btn sm ghost',
      text: 'Clear selection',
      on: {
        click: () => {
          state.draftOps.clear();
          state.formError = '';
          renderOperationsList();
          renderScopePreview();
          renderFormStatus();
        }
      }
    });
    const resetBtn = hasActive
      ? el('button', {
          type: 'button',
          cls: 'cm-btn sm ghost',
          text: 'Reset to active',
          on: {
            click: () => {
              resetDraftForAgent(ag.id);
              renderOperationsList();
              renderExpiryControls();
              renderScopePreview();
              renderFormStatus();
            }
          }
        })
      : null;

    refs.opsCount = opsCount;
    refs.clearOpsBtn = clearBtn;
    refs.resetOpsBtn = resetBtn;

    form.appendChild(
      el(
        'div',
        { cls: 'cm-ops-bar' },
        el('div', { cls: 'cm-finder' }, svgIcon('search', 'sm'), opSearch),
        opsCount,
        clearBtn,
        resetBtn
      )
    );

    const riskPills = el('div', { cls: 'cm-pills cm-risk-pills', attrs: { role: 'group', 'aria-label': 'Filter operations by risk level' } });
    refs.opRiskPills = riskPills;
    form.appendChild(riskPills);

    const opsList = el('div', { cls: 'cm-op-groups' });
    refs.opsList = opsList;
    form.appendChild(opsList);

    // Expiration fieldset
    const expiryFieldset = el(
      'fieldset',
      { cls: 'cm-expiry-box' },
      el('legend', { text: 'Grant expiration (required)' })
    );
    const presetsWrap = el('div', { cls: 'cm-expiry-presets', attrs: { role: 'group', 'aria-label': 'Expiration presets' } });
    const customWrap = el('div', { cls: 'cm-expiry-custom', hidden: true });
    const customInput = el('input', {
      id: 'cmCustomExpiry',
      type: 'datetime-local',
      cls: 'cm-input',
      value: state.draftCustomExpiry,
      disabled: !state.isOwner,
      attrs: { 'aria-label': 'Custom expiration date and time' },
      on: {
        input: e => {
          state.draftCustomExpiry = e.target.value;
          state.formError = '';
          renderExpiryReadout();
          renderScopePreview();
          renderFormStatus();
        }
      }
    });
    customWrap.appendChild(
      el(
        'label',
        { forId: 'cmCustomExpiry' },
        'Custom expiration (local time, converted to UTC ISO-8601)',
        customInput
      )
    );
    const expiryReadout = el('div', { cls: 'cm-expiry-readout', attrs: { 'aria-live': 'polite' } });

    refs.expiryPresets = presetsWrap;
    refs.customExpiryWrap = customWrap;
    refs.customExpiryInput = customInput;
    refs.expiryReadout = expiryReadout;

    expiryFieldset.appendChild(presetsWrap);
    expiryFieldset.appendChild(customWrap);
    expiryFieldset.appendChild(expiryReadout);
    form.appendChild(expiryFieldset);

    // Live scope risk & expiration preview container
    const previewBox = el('div', {
      cls: 'cm-preview',
      attrs: { 'aria-live': 'polite', 'aria-label': 'Grant scope risk and expiration preview' }
    });
    refs.previewBox = previewBox;
    form.appendChild(previewBox);

    const formErr = el('div', { cls: 'cm-form-err', attrs: { role: 'alert' } });
    refs.formErr = formErr;
    form.appendChild(formErr);

    const submitBtn = el('button', {
      type: 'submit',
      cls: 'cm-btn pri',
      attrs: { 'data-cm-action': 'submit-grant' }
    });
    refs.submitBtn = submitBtn;

    form.appendChild(
      el(
        'div',
        { cls: 'cm-form-foot' },
        el('span', { cls: 'cm-form-foot-note', text: 'Owner grants only · Revocable anytime' }),
        el('div', { cls: 'cm-form-actions' }, submitBtn)
      )
    );

    pad.appendChild(form);
    card.appendChild(pad);
    return card;
  }

  function renderOperationsList() {
    if (!refs.opsList) return;
    refs.opsList.replaceChildren();

    const ag = selectedAgent();
    const activeGrant = ag ? grantForAgent(ag.id) : null;
    const activeSet = new Set(activeGrant && activeGrant.active ? activeGrant.operations : []);
    const q = state.opQuery.trim().toLowerCase();

    const classified = state.operations.map(op => classifyOperation(op));
    if (refs.opRiskPills) {
      refs.opRiskPills.replaceChildren();
      const riskCounts = {
        all: classified.length,
        low: classified.filter(i => i.risk === 'low').length,
        medium: classified.filter(i => i.risk === 'medium').length,
        high: classified.filter(i => i.risk === 'high').length
      };
      const riskFilters = [
        { id: 'all', label: 'All (' + riskCounts.all + ')' },
        { id: 'low', label: 'Read-only (' + riskCounts.low + ')' },
        { id: 'medium', label: 'Writes (' + riskCounts.medium + ')' },
        { id: 'high', label: 'High risk (' + riskCounts.high + ')' }
      ];
      for (const rf of riskFilters) {
        refs.opRiskPills.appendChild(
          el('button', {
            type: 'button',
            cls: 'cm-pill',
            text: rf.label,
            attrs: { 'aria-pressed': state.opRiskFilter === rf.id ? 'true' : 'false', 'data-cm-risk-filter': rf.id },
            on: {
              click: () => {
                state.opRiskFilter = rf.id;
                renderOperationsList();
              }
            }
          })
        );
      }
    }

    const byRisk = state.opRiskFilter === 'all'
      ? classified
      : classified.filter(item => item.risk === state.opRiskFilter);

    const filtered = q
      ? byRisk.filter(item =>
          item.op.toLowerCase().includes(q) ||
          item.title.toLowerCase().includes(q) ||
          item.riskLabel.toLowerCase().includes(q) ||
          item.group.label.toLowerCase().includes(q) ||
          item.summary.toLowerCase().includes(q)
        )
      : byRisk;

    if (!filtered.length) {
      refs.opsList.appendChild(
        el(
          'div',
          { cls: 'cm-empty' },
          el('strong', { text: 'No matching operations' }),
          'Clear the operation filter to inspect all grantable operations.'
        )
      );
      return;
    }

    const grouped = new Map();
    const useGroups = classified.length >= 5;
    for (const item of filtered) {
      const key = useGroups ? item.group.id : 'all';
      const label = useGroups ? item.group.label : 'Available operations';
      if (!grouped.has(key)) grouped.set(key, { label, items: [] });
      grouped.get(key).items.push(item);
    }

    const opIndexByName = new Map(state.operations.map((op, i) => [op, i]));

    for (const group of grouped.values()) {
      const fieldset = el('fieldset', { cls: 'cm-op-group' });
      fieldset.appendChild(
        el(
          'legend',
          {},
          el('span', { text: group.label }),
          el('span', { text: group.items.length + ' op' + (group.items.length === 1 ? '' : 's') })
        )
      );

      for (const item of group.items) {
        const isChecked = state.draftOps.has(item.op);
        const wasActive = activeSet.has(item.op);
        const idx = opIndexByName.get(item.op);
        const cbId = 'cmOp-' + idx;
        const descId = cbId + '-desc';

        const diffSlot = el('span', { cls: 'cm-op-diff-slot' });
        updateDiffSlot(diffSlot, isChecked, wasActive);

        const rowCls = () => 'cm-op-row' +
          (state.draftOps.has(item.op) ? ' is-checked' : '') +
          (item.risk === 'high' ? ' is-high' : '') +
          (!state.isOwner || !state.subscriptionActive ? ' is-disabled' : '');

        const row = el('label', { cls: rowCls(), forId: cbId });
        const cb = el('input', {
          id: cbId,
          type: 'checkbox',
          checked: isChecked,
          disabled: !state.isOwner || !state.subscriptionActive || Boolean(state.busyAction),
          attrs: {
            value: item.op,
            'aria-describedby': descId,
            'data-cm-op': item.op,
            'data-cm-existing': wasActive ? 'true' : 'false'
          },
          on: {
            change: () => {
              if (cb.checked) state.draftOps.add(item.op);
              else state.draftOps.delete(item.op);
              state.formError = '';
              row.className = rowCls();
              updateDiffSlot(diffSlot, cb.checked, wasActive);
              renderScopePreview();
              renderFormStatus();
            }
          }
        });

        row.appendChild(cb);
        row.appendChild(
          el(
            'span',
            { cls: 'cm-op-body' },
            el(
              'span',
              { cls: 'cm-op-top' },
              el('span', { cls: 'cm-op-title', text: item.title, title:item.op }),
              makeChip(item.riskLabel, riskChipTone(item.risk), false),
              diffSlot
            ),
            el('span', { id: descId, cls: 'cm-op-desc', text: (state.metadata?.[item.op]?.description || item.summary).replace(/ Requires explicit mandate\.$/, '') })
          )
        );
        fieldset.appendChild(row);
      }

      refs.opsList.appendChild(fieldset);
    }
  }

  function updateDiffSlot(slot, isChecked, wasActive) {
    slot.replaceChildren();
    if (wasActive && isChecked) {
      slot.appendChild(makeChip('Active', 'good', false));
    } else if (!wasActive && isChecked) {
      slot.appendChild(makeChip('+ Adding', 'warn', false));
    } else if (wasActive && !isChecked) {
      slot.appendChild(makeChip('− Removing', 'stop', false));
    }
  }

  function renderExpiryControls() {
    if (!refs.expiryPresets) return;
    refs.expiryPresets.replaceChildren();

    const ag = selectedAgent();
    const activeGrant = ag ? grantForAgent(ag.id) : null;
    const hasFutureExisting = Boolean(
      activeGrant && activeGrant.active && Number.isFinite(activeGrant.expiresMs) && activeGrant.expiresMs > Date.now() + 10000
    );

    const choices = hasFutureExisting
      ? [{ id: 'existing', label: 'Keep current expiry' }, ...EXPIRY_PRESETS]
      : EXPIRY_PRESETS;

    for (const choice of choices) {
      const btn = el('button', {
        type: 'button',
        cls: 'cm-pill',
        text: choice.label,
        disabled: !state.isOwner || !state.subscriptionActive || Boolean(state.busyAction),
        attrs: {
          'aria-pressed': state.draftExpiryPreset === choice.id ? 'true' : 'false',
          'data-cm-expiry': choice.id
        },
        on: {
          click: () => {
            state.draftExpiryPreset = choice.id;
            if (choice.id === 'custom' && !state.draftCustomExpiry) {
              state.draftCustomExpiry = toDateTimeLocalValue(new Date(Date.now() + 24 * 3600 * 1000));
            }
            state.formError = '';
            renderExpiryControls();
            renderScopePreview();
            renderFormStatus();
            if (choice.id === 'custom' && refs.customExpiryInput) {
              refs.customExpiryInput.focus({ preventScroll: true });
            }
          }
        }
      });
      refs.expiryPresets.appendChild(btn);
    }

    if (refs.customExpiryWrap) {
      refs.customExpiryWrap.hidden = state.draftExpiryPreset !== 'custom';
    }
    if (refs.customExpiryInput) {
      refs.customExpiryInput.min = toDateTimeLocalValue(new Date(Date.now() + 60 * 1000));
      refs.customExpiryInput.value = state.draftCustomExpiry;
      refs.customExpiryInput.disabled = !state.isOwner || !state.subscriptionActive || Boolean(state.busyAction);
    }
    renderExpiryReadout();
  }

  function renderExpiryReadout() {
    if (!refs.expiryReadout) return;
    refs.expiryReadout.replaceChildren();
    const exp = computeDraftExpiry();
    if (!exp.valid) {
      refs.expiryReadout.appendChild(svgIcon('alert', 'sm'));
      refs.expiryReadout.appendChild(el('span', { text: exp.error }));
      return;
    }
    refs.expiryReadout.appendChild(svgIcon('clock', 'sm'));
    refs.expiryReadout.appendChild(
      el('span', { text: 'Expires in ' + fmtDurationMs(exp.msRemaining) + ' · ' + fmtDateTime(exp.date.valueOf()) })
    );
    refs.expiryReadout.appendChild(el('span', { cls: 'cm-mono', text: '(' + exp.iso + ')' }));
  }

  function renderScopePreview() {
    if (!refs.previewBox) return;
    refs.previewBox.replaceChildren();

    const ag = selectedAgent();
    const selected = orderedSelectedOperations();
    const exp = computeDraftExpiry();
    const activeGrant = ag ? grantForAgent(ag.id) : null;
    const activeSet = new Set(activeGrant && activeGrant.active ? activeGrant.operations : []);

    if (!selected.length) {
      refs.previewBox.className = 'cm-preview';
      refs.previewBox.appendChild(
        el(
          'div',
          { cls: 'cm-preview-head' },
          el('strong', { text: 'Scope risk & expiration preview' }),
          makeChip('0 scopes selected', 'muted', false)
        )
      );
      refs.previewBox.appendChild(
        el('p', {
          cls: 'cm-preview-summary',
          text: activeSet.size
            ? 'No operations selected. To remove all access for this agent, use Revoke grant above.'
            : 'Select one or more operations above to inspect scope risks, workspace boundary impact, and exact expiration before granting.'
        })
      );
      return;
    }

    const items = selected.map(op => classifyOperation(op));
    const highItems = items.filter(i => i.risk === 'high');
    const medItems = items.filter(i => i.risk === 'medium');
    const lowItems = items.filter(i => i.risk === 'low');

    const overallRisk = highItems.length ? 'high' : (medItems.length ? 'medium' : 'low');
    const overallLabel = overallRisk === 'high'
      ? 'High risk scope'
      : (overallRisk === 'medium' ? 'Moderate risk (writes)' : 'Low risk (read-only)');

    refs.previewBox.className = 'cm-preview risk-' + overallRisk;
    refs.previewBox.appendChild(
      el(
        'div',
        { cls: 'cm-preview-head' },
        el('strong', { text: 'Scope risk & expiration preview' }),
        makeChip(overallLabel, riskChipTone(overallRisk), true)
      )
    );

    const breakdown = [];
    if (highItems.length) breakdown.push(highItems.length + ' high risk');
    if (medItems.length) breakdown.push(medItems.length + ' moderate');
    if (lowItems.length) breakdown.push(lowItems.length + ' read-only');

    refs.previewBox.appendChild(
      el('p', {
        cls: 'cm-preview-summary',
        text: (ag ? ag.displayName : 'Selected agent') + ' will hold ' + selected.length +
          ' scoped operation' + (selected.length === 1 ? '' : 's') + ' (' + breakdown.join(', ') + ')' +
          (exp.valid ? ' until ' + fmtDateTime(exp.date.valueOf()) + '.' : '.')
      })
    );

    const added = selected.filter(op => !activeSet.has(op));
    const kept = selected.filter(op => activeSet.has(op));
    const removed = [...activeSet].filter(op => !state.draftOps.has(op));
    if (activeSet.size > 0 || added.length > 0) {
      const diffRow = el('div', { cls: 'cm-preview-diff' });
      if (added.length) diffRow.appendChild(makeChip('+' + added.length + ' adding', 'warn', false));
      if (kept.length) diffRow.appendChild(makeChip(kept.length + ' unchanged', 'good', false));
      if (removed.length) diffRow.appendChild(makeChip('−' + removed.length + ' removing', 'stop', false));
      refs.previewBox.appendChild(diffRow);
    }

    const advisories = [];
    const seenAdv = new Set();
    for (const item of [...highItems, ...medItems]) {
      if (item.advisory && !seenAdv.has(item.advisory)) {
        seenAdv.add(item.advisory);
        advisories.push(item.advisory);
      }
    }
    if (highItems.length) {
      advisories.unshift('Elevated operations included: ' + highItems.map(i => i.op).join(', ') + '.');
    }
    if (ag && ag.isLinked) {
      advisories.push('Linked agent boundary: applies strictly to this workspace (' + (state.workspaceName || state.workspaceId || 'current') + ') only.');
    }
    if (ag && !ag.enabled) {
      advisories.push('Agent is currently disabled; grant will not take effect until an owner enables the agent.');
    }
    if (exp.valid && exp.longLived) {
      advisories.push('Long-lived expiration (' + fmtDurationMs(exp.msRemaining) + '): prefer shorter durations (1–24 hours) for least-privilege access.');
    }
    if (exp.valid) {
      advisories.push('Exact UTC expiry: ' + exp.iso + ' (revocable immediately by any workspace owner).');
    }

    if (advisories.length) {
      refs.previewBox.appendChild(
        el('ul', { cls: 'cm-preview-list' }, advisories.map(line => el('li', { text: line })))
      );
    }
  }

  function renderFormStatus() {
    const ag = selectedAgent();
    const activeGrant = ag ? grantForAgent(ag.id) : null;
    const hasActive = Boolean(activeGrant && activeGrant.active);
    const count = state.draftOps.size;
    const exp = computeDraftExpiry();
    const isGranting = Boolean(ag && state.busyAction === 'grant:' + ag.id);

    if (refs.opsCount) {
      refs.opsCount.textContent = count + ' of ' + state.operations.length + ' selected';
    }
    if (refs.clearOpsBtn) {
      refs.clearOpsBtn.disabled = !state.isOwner || !state.subscriptionActive || Boolean(state.busyAction) || count === 0;
    }
    if (refs.resetOpsBtn) {
      refs.resetOpsBtn.disabled = !state.isOwner || !state.subscriptionActive || Boolean(state.busyAction);
    }
    if (refs.formErr) {
      refs.formErr.textContent = state.formError || (!exp.valid && count > 0 ? exp.error : '');
    }
    if (refs.submitBtn) {
      refs.submitBtn.disabled = !state.isOwner || !state.subscriptionActive || Boolean(state.busyAction) || count === 0 || !exp.valid;
      refs.submitBtn.textContent = isGranting
        ? 'Saving grant…'
        : (!state.subscriptionActive
            ? 'Subscription inactive'
            : (hasActive
                ? 'Update grant (' + count + ' scope' + (count === 1 ? '' : 's') + ')'
                : 'Grant ' + count + ' scope' + (count === 1 ? '' : 's')));
    }
  }

  // ---------- OAuth Connections Revocation Renderer ----------

  function renderOAuthList() {
    if (!refs.oauthList) return;
    refs.oauthList.replaceChildren();

    if (state.oauth.loading && !state.oauth.loaded) {
      refs.oauthList.appendChild(
        el(
          'div',
          { cls: 'cm-empty', attrs: { role: 'status', 'aria-live': 'polite' } },
          el('strong', { text: 'Loading OAuth connections…' }),
          'Fetching connected OAuth clients for this workspace.'
        )
      );
      return;
    }

    if (state.oauth.error) {
      refs.oauthList.appendChild(
        el(
          'div',
          { cls: 'cm-empty', attrs: { role: 'alert' } },
          el('strong', { text: 'Could not load OAuth connections' }),
          state.oauth.error,
          el(
            'div',
            { cls: 'cm-empty-actions' },
            el('button', {
              type: 'button',
              cls: 'cm-btn sm pri',
              text: 'Try again',
              on: { click: () => loadOAuthConnections() }
            })
          )
        )
      );
      return;
    }

    const q = state.oauth.query.trim().toLowerCase();
    const list = state.oauth.connections.filter(c => {
      if (!q) return true;
      const hay = [c.clientName, c.clientId, c.agentName, c.scopes.join(' ')].join(' ').toLowerCase();
      return hay.includes(q);
    });

    if (!list.length) {
      refs.oauthList.appendChild(
        el(
          'div',
          { cls: 'cm-empty' },
          el('strong', {
            text: state.oauth.connections.length ? 'No matching OAuth connections' : 'No OAuth connections in this workspace'
          }),
          state.oauth.connections.length
            ? 'Adjust the search filter to see all OAuth connections.'
            : 'When an external OAuth client is authorized for this workspace, you can inspect scopes and revoke tokens here.'
        )
      );
      return;
    }

    for (const conn of list) {
      const isRevoking = state.busyAction === 'oauth_revoke:' + conn.id;
      const confirmOpen = state.oauth.confirmRevokeId === conn.id;
      const soon = conn.active && Number.isFinite(conn.expiresMs) && (conn.expiresMs - Date.now()) <= EXPIRING_SOON_MS;
      const statusChip = conn.active
        ? makeChip(soon ? 'Active · Expiring soon' : 'Active', soon ? 'warn' : 'good', true)
        : (conn.revoked ? makeChip('Revoked', 'muted', false) : makeChip('Expired', 'warn', false));

      const row = el('div', { cls: 'cm-oauth-row' + (conn.revoked ? ' is-revoked' : '') });
      const actionBtn = state.isOwner && state.oauthAdapter?.revoke && conn.active
        ? el('button', {
            type: 'button',
            cls: 'cm-btn sm danger',
            text: isRevoking ? 'Revoking…' : 'Revoke connection',
            disabled: Boolean(state.busyAction) || confirmOpen,
            on: {
              click: () => {
                state.oauth.confirmRevokeId = conn.id;
                renderOAuthList();
              }
            }
          })
        : null;

      row.appendChild(
        el(
          'div',
          { cls: 'cm-oauth-top' },
          el(
            'div',
            { cls: 'cm-oauth-info' },
            el(
              'div',
              { cls: 'cm-oauth-title' },
              el('strong', { text: conn.clientName }),
              statusChip,
              conn.clientId ? el('span', { cls: 'cm-mono', text: conn.clientId }) : null
            ),
            conn.agentName || conn.agentId
              ? el('small', { text: 'Agent: ' + (conn.agentName || shortId(conn.agentId)) })
              : null
          ),
          actionBtn
        )
      );

      if (conn.scopes.length) {
        row.appendChild(
          el(
            'div',
            { cls: 'cm-scope-tags' },
            conn.scopes.map(s => makeChip(s, riskChipTone(classifyOperation(s).risk), false))
          )
        );
      }

      const meta = [];
      if (conn.createdAt) meta.push(el('span', { cls: 'cm-grant-meta-item', text: 'Authorized ' + fmtDateTime(conn.createdAt) }));
      if (conn.lastUsedAt) meta.push(el('span', { cls: 'cm-grant-meta-item', text: 'Last used ' + fmtDateTime(conn.lastUsedAt) }));
      if (conn.expiresAt) meta.push(el('span', { cls: 'cm-grant-meta-item', text: (conn.expired ? 'Expired ' : 'Expires ') + fmtDateTime(conn.expiresAt) }));
      if (conn.revokedAt) meta.push(el('span', { cls: 'cm-grant-meta-item', text: 'Revoked ' + fmtDateTime(conn.revokedAt) }));
      if (meta.length) {
        row.appendChild(el('div', { cls: 'cm-grant-meta' }, meta));
      }

      if (confirmOpen && state.isOwner) {
        row.appendChild(
          el(
            'div',
            { cls: 'cm-revoke-confirm', attrs: { role: 'alert' } },
            el(
              'div',
              { cls: 'cm-notice-body' },
              el('strong', { text: 'Confirm OAuth revocation for ' + conn.clientName + ': ' }),
              (conn.scopes.length ? 'Revokes scopes (' + conn.scopes.join(', ') + '). ' : '') +
                'Active OAuth tokens for this client in this workspace will stop working immediately.'
            ),
            el(
              'div',
              { cls: 'cm-revoke-actions' },
              el('button', {
                type: 'button',
                cls: 'cm-btn sm',
                text: 'Cancel',
                disabled: Boolean(state.busyAction),
                on: {
                  click: () => {
                    state.oauth.confirmRevokeId = '';
                    renderOAuthList();
                  }
                }
              }),
              el('button', {
                type: 'button',
                cls: 'cm-btn sm pri-danger',
                text: isRevoking ? 'Revoking…' : 'Confirm revoke',
                disabled: Boolean(state.busyAction),
                on: { click: () => revokeOAuthConnection(conn) }
              })
            )
          )
        );
      }

      refs.oauthList.appendChild(row);
    }
  }

  function renderAllDynamic() {
    renderBanner();
    renderTabs();
    renderAgentFilterPills();
    renderAgentList();
    renderDetail();
    renderFooter();
  }

  // ---------- Modal Shell Mount & Teardown ----------

  function mountShell() {
    const existing = document.getElementById('cmPortal');
    if (existing) existing.remove();

    const portal = el('div', {
      id: 'cmPortal',
      on: {
        click: e => {
          if (e.target === portal) closeInternal(true);
        }
      }
    });

    const refreshBtn = el(
      'button',
      {
        type: 'button',
        cls: 'cm-btn sm',
        attrs: { 'aria-label': 'Refresh workspace grants' },
        on: {
          click: () => {
            if (state.activeTab === 'oauth' && state.oauthAdapter?.list) {
              loadOAuthConnections();
            } else {
              loadMandates();
            }
          }
        }
      },
      svgIcon('refresh', 'sm'),
      'Refresh'
    );

    const closeBtn = el(
      'button',
      {
        type: 'button',
        cls: 'cm-iconbtn',
        attrs: { 'aria-label': 'Close scoped permission grants dialog', 'data-cm-action': 'close' },
        on: { click: () => closeInternal(true) }
      },
      svgIcon('close')
    );

    const subItems = [
      el('span', { text: 'Workspace: ' + (state.workspaceName || shortId(state.workspaceId) || 'Current') }),
      makeChip('Owner grants only', state.isOwner ? 'good' : 'warn', false)
    ];

    const header = el(
      'header',
      { cls: 'cm-head' },
      el(
        'div',
        { cls: 'cm-head-id' },
        el('span', { cls: 'cm-mark', attrs: { 'aria-hidden': 'true' } }, svgIcon('shield', 'lg')),
        el(
          'div',
          { cls: 'cm-head-title' },
          el('h2', { id: 'cmTitle', text: 'Agent permissions' }),
          el('div', { id: 'cmSubtitle', cls: 'cm-head-sub' }, subItems)
        )
      ),
      el('div', { cls: 'cm-head-actions' }, refreshBtn, closeBtn)
    );

    // Optional tab bar when separate OAuth contract is supplied
    let tabsBar = null;
    let grantsTabBtn = null;
    let oauthTabBtn = null;
    let grantsCountPill = null;
    let oauthCountPill = null;

    if (state.oauthAdapter) {
      grantsCountPill = el('span', { cls: 'cm-tab-pill', hidden: true });
      oauthCountPill = el('span', { cls: 'cm-tab-pill', hidden: true });

      const onTabKeydown = e => {
        if (e.key === 'ArrowRight' || e.key === 'ArrowLeft' || e.key === 'Home' || e.key === 'End') {
          e.preventDefault();
          const next = state.activeTab === 'grants' ? 'oauth' : 'grants';
          if (e.key === 'Home') selectTab('grants', true);
          else if (e.key === 'End') selectTab('oauth', true);
          else selectTab(next, true);
        }
      };

      grantsTabBtn = el(
        'button',
        {
          type: 'button',
          id: 'cmTabGrants',
          cls: 'cm-tab',
          attrs: { role: 'tab', 'aria-selected': 'true', 'aria-controls': 'cmPanelGrants', tabindex: '0' },
          on: { click: () => selectTab('grants', false), keydown: onTabKeydown }
        },
        svgIcon('shield', 'sm'),
        el('span', { text: 'Permission grants' }),
        grantsCountPill
      );

      oauthTabBtn = el(
        'button',
        {
          type: 'button',
          id: 'cmTabOAuth',
          cls: 'cm-tab',
          attrs: { role: 'tab', 'aria-selected': 'false', 'aria-controls': 'cmPanelOAuth', tabindex: '-1' },
          on: { click: () => selectTab('oauth', false), keydown: onTabKeydown }
        },
        svgIcon('key', 'sm'),
        el('span', { text: 'OAuth connections' }),
        oauthCountPill
      );

      tabsBar = el(
        'div',
        { cls: 'cm-tabs-bar' },
        el('div', { cls: 'cm-tabs', attrs: { role: 'tablist', 'aria-label': 'Mandate sections' } }, grantsTabBtn, oauthTabBtn)
      );
    }

    const bannerSlot = el('div', { cls: 'cm-banner-slot' });

    // Grants panel (split rail + detail)
    const agentSearch = el('input', {
      id: 'cmAgentSearch',
      type: 'search',
      cls: 'cm-input',
      placeholder: 'Search agents or linked origins…',
      attrs: { 'aria-label': 'Search workspace and linked agents', autocomplete: 'off' },
      on: {
        input: e => {
          state.agentQuery = e.target.value;
          renderAgentList();
        }
      }
    });
    const agentFilterPills = el('div', { cls: 'cm-pills', attrs: { role: 'group', 'aria-label': 'Filter agents' } });
    const agentList = el('div', { cls: 'cm-agent-list', attrs: { role: 'region', 'aria-label': 'Workspace agents' } });

    const rail = el(
      'aside',
      { cls: 'cm-rail', attrs: { 'aria-label': 'Agents directory' } },
      el('div', { cls: 'cm-rail-head' }, el('div', { cls: 'cm-finder' }, svgIcon('search', 'sm'), agentSearch), agentFilterPills),
      agentList
    );

    const detail = el('div', { cls: 'cm-detail' });
    const split = el('div', { cls: 'cm-split' }, rail, detail);

    const grantsPanel = el(
      'div',
      {
        id: 'cmPanelGrants',
        cls: 'cm-main',
        attrs: state.oauthAdapter ? { role: 'tabpanel', 'aria-labelledby': 'cmTabGrants' } : {}
      },
      split
    );

    // Optional OAuth revocation panel
    let oauthPanel = null;
    let oauthList = null;
    if (state.oauthAdapter) {
      const oauthSearch = el('input', {
        id: 'cmOAuthSearch',
        type: 'search',
        cls: 'cm-input',
        placeholder: 'Search OAuth clients or scopes…',
        attrs: { 'aria-label': 'Search OAuth connections', autocomplete: 'off' },
        on: {
          input: e => {
            state.oauth.query = e.target.value;
            renderOAuthList();
          }
        }
      });
      oauthList = el('div', { cls: 'cm-card' });
      oauthPanel = el(
        'div',
        {
          id: 'cmPanelOAuth',
          cls: 'cm-oauth-body',
          hidden: true,
          attrs: { role: 'tabpanel', 'aria-labelledby': 'cmTabOAuth' }
        },
        el(
          'div',
          { cls: 'cm-notice info' },
          svgIcon('info'),
          el(
            'div',
            { cls: 'cm-notice-body' },
            el('strong', { text: 'Workspace OAuth revocation: ' }),
            'Inspect active OAuth clients for this workspace and revoke tokens immediately. Managed via a separate OAuth revocation contract.'
          )
        ),
        el(
          'div',
          { cls: 'cm-oauth-toolbar' },
          el('div', { cls: 'cm-finder' }, svgIcon('search', 'sm'), oauthSearch),
          el('button', {
            type: 'button',
            cls: 'cm-btn sm',
            text: 'Refresh connections',
            on: { click: () => loadOAuthConnections() }
          })
        ),
        oauthList
      );
    }

    const footerSummary = el('span', { text: '' });
    const footer = el(
      'footer',
      { cls: 'cm-foot' },
      footerSummary,
      el('span', { text: 'Press Esc to close' })
    );

    const sheet = el(
      'div',
      {
        id: 'cmDialog',
        cls: 'cm-sheet',
        attrs: {
          role: 'dialog',
          'aria-modal': 'true',
          'aria-labelledby': 'cmTitle',
          'aria-describedby': 'cmSubtitle'
        }
      },
      header,
      tabsBar,
      bannerSlot,
      grantsPanel,
      oauthPanel,
      footer
    );

    portal.appendChild(sheet);
    document.body.appendChild(portal);

    refs = {
      portal,
      sheet,
      closeBtn,
      refreshBtn,
      tabsBar,
      grantsTabBtn,
      oauthTabBtn,
      grantsCountPill,
      oauthCountPill,
      bannerSlot,
      grantsPanel,
      oauthPanel,
      split,
      agentFilterPills,
      agentList,
      detail,
      oauthList,
      footerSummary
    };

    if (!docKeyBound) {
      docKeyBound = true;
      document.addEventListener('keydown', onDocumentKeydown, true);
    }
    document.body.classList.add('cm-open');
    closeBtn.focus({ preventScroll: true });
  }

  function closeInternal(restoreFocus) {
    const wasOpen = state.isOpen;
    const prevTrigger = state.lastTrigger;
    const onCloseCb = state.onCloseCb;

    // Invalidate every in-flight promise and wipe all volatile state immediately.
    sessionEpoch += 1;
    state = freshState();
    refs = {};

    const portal = document.getElementById('cmPortal');
    if (portal) {
      portal.replaceChildren();
      portal.remove();
    }
    if (document.body) {
      document.body.classList.remove('cm-open');
    }
    if (docKeyBound) {
      docKeyBound = false;
      document.removeEventListener('keydown', onDocumentKeydown, true);
    }

    if (restoreFocus && wasOpen && prevTrigger && prevTrigger.isConnected && typeof prevTrigger.focus === 'function') {
      try {
        prevTrigger.focus({ preventScroll: true });
      } catch {}
    }

    if (wasOpen && typeof onCloseCb === 'function') {
      try {
        onCloseCb();
      } catch {}
    }
  }

  // ---------- Public API: window.CometMandates ----------

  function open(options) {
    const opts = options && typeof options === 'object' ? options : {};
    const trigger = document.activeElement;

    // Always clear previous session/workspace state before opening (handles workspace switches without prior close()).
    closeInternal(false);

    const roleStr = typeof opts.role === 'string' ? opts.role.trim().toLowerCase() : '';
    const isOwner = opts.isOwner === false ? false : (roleStr ? roleStr === 'owner' : true);

    const normalizedAgents = [];
    const seenIds = new Set();
    if (Array.isArray(opts.agents)) {
      for (const raw of opts.agents) {
        const ag = normalizeAgent(raw);
        if (ag && !seenIds.has(ag.id)) {
          seenIds.add(ag.id);
          normalizedAgents.push(ag);
        }
      }
    }

    state.isOpen = true;
    state.workspaceId = String(opts.workspaceId || '').trim();
    state.workspaceName = String(opts.workspaceName || '').trim();
    state.isOwner = isOwner;
    state.subscriptionActive = opts.subscriptionActive !== false;
    state.mcpUrl = String(opts.mcpUrl || '').trim();
    state.callFn = typeof opts.call === 'function' ? opts.call : null;
    state.oauthAdapter = normalizeOAuthContract(opts);
    state.onCloseCb = typeof opts.onClose === 'function' ? opts.onClose : null;
    state.onChangeCb = typeof opts.onChange === 'function' ? opts.onChange : null;
    state.onCreateAgentCb = typeof opts.onCreateAgent === 'function' ? opts.onCreateAgent : null;
    state.onOpenBillingCb = typeof opts.onOpenBilling === 'function' ? opts.onOpenBilling : null;
    state.lastTrigger = trigger;
    state.agents = normalizedAgents;

    const requestedAgentId = String(opts.initialAgentId || opts.agentId || '').trim();
    if (requestedAgentId && normalizedAgents.some(a => a.id === requestedAgentId)) {
      state.selectedAgentId = requestedAgentId;
    } else {
      state.selectedAgentId = normalizedAgents[0]?.id || '';
    }
    resetDraftForAgent(state.selectedAgentId);

    mountShell();
    if (opts.initialTab === 'oauth' && state.oauthAdapter) {
      selectTab('oauth', false);
    }
    renderAllDynamic();
    loadMandates();
  }

  function close() {
    closeInternal(false);
  }

  function getState() {
    return {
      isOpen: state.isOpen,
      workspaceId: state.workspaceId,
      activeTab: state.activeTab,
      selectedAgentId: state.selectedAgentId,
      activeGrantCount: state.grants.filter(g => g.active).length,
      agentCount: allInspectableAgents().length
    };
  }

  window.CometMandates = Object.freeze({
    open,
    close,
    isOpen: () => state.isOpen,
    getState
  });
})();
