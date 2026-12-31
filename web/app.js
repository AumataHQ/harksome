'use strict';

const $ = id => document.getElementById(id);
const esc = v => String(v ?? '').replace(/[&<>"']/g, c => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
}[c]));

const ICONS = {
  Inbox: 'M3 13l3-9h12l3 9v6a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1zM3 13h5l1.8 3h4.4l1.8-3h5',
  People: 'M3 20v-2a5 5 0 0 1 5-5h2a5 5 0 0 1 5 5v2M12.5 7a3.5 3.5 0 1 1-7 0 3.5 3.5 0 1 1 7 0M16 4a3.5 3.5 0 0 1 0 6.5M18 14a5 5 0 0 1 3 5v1',
  Campaigns: 'M3 11l18-7-7 18-3-8-8-3z',
  Pipeline: 'M3 6a2 2 0 0 1 2-2h5l2 3h7a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2zM3 10h18',
  Activity: 'M2 12h5l3-9 4 18 3-9h5',
  Settings: 'M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z',
  Goals: 'M16 4a9 9 0 1 0 4 4M16 12a4 4 0 1 1-4-4M12 12l6-6m-1 1V4l3-3v3h3l-3 3z',
  Agents: 'M8 7V5a4 4 0 0 1 8 0v2M4 10a3 3 0 0 1 3-3h10a3 3 0 0 1 3 3v7a3 3 0 0 1-3 3H7a3 3 0 0 1-3-3zM9 12v3m6-3v3M1.5 12v3m21-3v3',
  search: 'M17 10a7 7 0 1 0-14 0 7 7 0 1 0 14 0M15 15l6 6',
  down: 'M6 9l6 6 6-6',
  up: 'M6 15l6-6 6 6',
  right: 'M9 5l7 7-7 7',
  back: 'M20 12H4m7-7-7 7 7 7',
  mail: 'M3 6q0-1 1-1h16q1 0 1 1v12q0 1-1 1H4q-1 0-1-1zM3 7l9 6 9-6',
  more: 'M5 12a.9.9 0 1 1-1.8 0 .9.9 0 1 1 1.8 0M13 12a1 1 0 1 1-2 0 1 1 0 1 1 2 0M21 12a1 1 0 1 1-2 0 1 1 0 1 1 2 0',
  check: 'M5 12l4.5 4.5L20 6',
  stop: 'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M6 6l12 12',
  x: 'M6 6l12 12M6 18 18 6',
  clock: 'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M12 7v5l3 2',
  lock: 'M5 10h14v11H5zM8 10V7a4 4 0 0 1 8 0v3M12 14v3',
  shield: 'M12 2l8 3v6c0 5-4 9-8 11-4-2-8-6-8-11V5zM8.5 12l2.5 2.5 4.5-5',
  flask: 'M9 3h6m-5 0v7L4 19q-1 2 2 2h12q3 0 2-2l-6-9V3M8 14h8',
  add: 'M12 5v14M5 12h14',
  news: 'M4 4h13v14a2 2 0 0 0 4 0V8h-4M19 20H6a2 2 0 0 1-2-2zM8 8h5M8 12h5M8 16h3',
  refresh: 'M20 5v6h-6M4 19v-6h6M4 9a8.5 8.5 0 0 1 16 1M20 15a8.5 8.5 0 0 1-16-1',
  building: 'M4 21V3h11v18M15 10h5v11M2 21h20M8 7h3M8 11h3M8 15h3',
  edit: 'M5 15L17 3l4 4-12 12-5 1zM14 6l4 4',
  note: 'M4 4h16v11l-5 5H4zM14 20v-6h6M8 9h7',
  pause: 'M9 6v12M15 6v12',
  play: 'M7 5l12 7-12 7z',
  alert: 'M12 9v4m0 4h.01M10.3 3.9L1.8 18.2A2 2 0 0 0 3.5 21h17a2 2 0 0 0 1.7-2.8L13.7 3.9a2 2 0 0 0-3.4 0z',
  plug: 'M12 22v-5M9 8V2M15 8V2M18 8v5a6 6 0 0 1-12 0V8z',
  calendar: 'M4 6h16v14H4zM8 3v4M16 3v4M4 10h16',
  exit: 'M10 4H4v16h6m5-13 5 5-5 5m5-5H9',
  history: 'M3 12a9 9 0 1 0 3-6.7L3 8m0-5v5h5M12 7v5l3 2',
  copy: 'M9 9h10v11H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1',
  external: 'M14 5h5v5M10 14L19 5M19 14v5H5V5h5'
};

const I = k => '<svg class="icon" aria-hidden="true" viewBox="0 0 24 24"><path d="' + (ICONS[k] || ICONS.Activity) + '"/></svg>';
document.querySelectorAll('i[data-i]').forEach(el => { el.outerHTML = I(el.dataset.i); });

const STORAGE_KEY = 'agent-crm-session';
const SCREENS = ['Inbox', 'People', 'Campaigns', 'Pipeline', 'Activity', 'Settings'];
const RECORD_KINDS = [
  ['deal', 'Deals', 'Deal'],
  ['company', 'Companies', 'Company'],
  ['task', 'Tasks', 'Task'],
  ['meeting', 'Meetings', 'Meeting'],
  ['ticket', 'Tickets', 'Ticket']
];
const WEEKDAYS = { 1: 'Mon', 2: 'Tue', 3: 'Wed', 4: 'Thu', 5: 'Fri', 6: 'Sat', 7: 'Sun' };

let token = '';
let emailEnabled = false;
let signupEnabled = false;
let selectedWorkspace = sessionStorage.getItem('comet.workspace') || '';
let pendingCode = '';
const cookieSession = () => typeof token === 'symbol';
let S = null;
let extraContacts = new Map();
let rawSnapshot = '';
let reqSeq = 0;
let fetching = false;
let busy = false;
let notifyTimer = null;
let previousFocus = null;
let pendingPolicy = null;
let searchIndex = 0;
let unipileAccountsBySender = new Map();
let mailboxSetup = null;
let unipileRaw = '';
let unipileErrors = new Map();
let issueErrors = new Map();
let activeHostedSession = null;

// UI view state
let page = 'Inbox';
let historyView = false;
let openKey = null; // null = auto-open first pending; '' = none open; '<kind>:<id>' = specific
let selectedPersonId = null;
let viewingPerson = false;
let peopleFilter = '';
let campaignTab = 0; // 0 = Outreach, 1 = Newsletters, 2 = Audiences
let selectedCampaignId = null;
let viewingCampaign = false;
let pipelineKind = 'deal';
let pipelineStage = '__all__';
let selectedRecordId = null;
let activityQuery = '';
let activityActor = '__all__';
let activityCategory = '__all__';
let settingsTab = 0; // 0 = Connected agents, 1 = Accounts & Unipile, 2 = Goals, 3 = Outreach authority (when S.outreach present)
let selectedAgentId = null;
let grantFilter = 'active'; // 'active' | 'all'
let inviteDraftOverrides = new Map();
let goBack = null;

// Lookup helpers
const loadedContactById = id => S?.contacts.find(c => c.id === id) || null;
const contactById = id => loadedContactById(id) || extraContacts.get(id)?.contact || null;
const recordById = id => S?.records.find(r => r.id === id) || null;
const agentById = id => S?.agents.find(a => a.id === id) || null;
const senderById = id => S?.senders.find(s => s.id === id) || null;
const audienceById = id => S?.audiences.find(u => u.id === id) || null;
const campaignById = id => S?.campaigns.find(c => c.id === id) || null;
const planById = id => S?.plans.find(p => p.id === id) || null;
const goalById = id => S?.goals.find(g => g.id === id) || null;
const editionById = id => S?.editions.find(e => e.id === id) || null;
const actionById = id => S?.actions.find(a => a.id === id) || null;
const deliveryIssues = () => S?.delivery_issues || [];
const issueByTouchId = id => deliveryIssues().find(x => x.id === id) || null;
const issueByDeliveryId = id => deliveryIssues().find(x => x.delivery_id === id) || null;
const promptFor = cid => S?.prompts.find(p => p.contact_id === cid) || extraContacts.get(cid)?.prompt || null;

function isProspectOutreachEnabled() {
  return Boolean(outreachState()?.prospects_enabled);
}

function isRestrictedLiveMode() {
  return !isProspectOutreachEnabled() && S?.simulation?.mode === 'restricted';
}

function isUnipileV2() {
  return Boolean(S?.simulation?.unipile_v2);
}

function isLiveTestMode() {
  if (isProspectOutreachEnabled()) return true;
  const sim = S?.simulation;
  if (!sim) return false;
  return Boolean(sim.external_delivery) || sim.mode === 'restricted' || (Boolean(sim.mode) && sim.mode !== 'simulation');
}

// ---------- Outreach Oversight Contract & Normalizers (optional S.outreach) ----------
// Omitted completely when S.outreach is absent. Server validates every command.

const OUTREACH_CHANNEL_OPTIONS = [
  ['email', 'Email'],
  ['linkedin', 'LinkedIn']
];

const DEFAULT_GRANT_DAILY_LIMIT = 25;

function outreachState() {
  return S && S.outreach && typeof S.outreach === 'object' && !Array.isArray(S.outreach)
    ? S.outreach
    : null;
}

function outreachCampaigns() {
  const out = outreachState();
  const src = Array.isArray(out?.campaigns) ? out.campaigns : (S?.campaigns || []);
  return src.filter(x => x && x.id).map(x => {
    const fallbackCamp = campaignById(String(x.id));
    return {
      id: String(x.id),
      name: String(x.name || x.id),
      version: Number.isInteger(x.version) ? x.version : null,
      audience_id: String(x.audience_id || fallbackCamp?.audience_id || '')
    };
  });
}

function outreachAudiences() {
  const out = outreachState();
  const src = Array.isArray(out?.audiences) ? out.audiences : (S?.audiences || []);
  return src.filter(x => x && x.id).map(x => ({
    id: String(x.id),
    name: String(x.name || x.id),
    version: Number.isInteger(x.version) ? x.version : null
  }));
}

const outreachCampaignById = id => outreachCampaigns().find(c => c.id === id) || campaignById(id);
const outreachAudienceById = id => outreachAudiences().find(u => u.id === id) || audienceById(id);

function safeLinkedinUrl(raw) {
  const s = String(raw || '').trim();
  if (!s) return null;
  if (/^[A-Za-z0-9][A-Za-z0-9._-]{0,119}$/.test(s)) {
    return 'https://www.linkedin.com/in/' + encodeURIComponent(s);
  }
  try {
    const u = new URL(s);
    if (u.username || u.password) return null;
    const host = u.hostname.toLowerCase();
    if (u.protocol === 'https:' && (host === 'linkedin.com' || host.endsWith('.linkedin.com'))) {
      return u.toString();
    }
  } catch {}
  return null;
}

function fmtEditionDate(val) {
  if (!val) return '—';
  const raw = String(val).trim();
  if (/^\d{4}-\d{2}-\d{2}$/.test(raw)) {
    const d = new Date(raw + 'T00:00:00Z');
    if (Number.isFinite(d.valueOf())) {
      return d.toLocaleDateString(undefined, { timeZone: 'UTC', year: 'numeric', month: 'short', day: 'numeric' });
    }
    return raw;
  }
  const d = new Date(raw);
  if (!Number.isFinite(d.valueOf())) return raw;
  return d.toLocaleString(undefined, { year: 'numeric', month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
}

function toDateTimeLocalValue(iso) {
  if (!iso) return '';
  const d = new Date(iso);
  if (!Number.isFinite(d.valueOf())) return '';
  const pad = n => String(n).padStart(2, '0');
  return d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate()) + 'T' + pad(d.getHours()) + ':' + pad(d.getMinutes());
}

async function copyTextToClipboard(text, label) {
  const value = String(text ?? '');
  if (!value) {
    notify('Nothing to copy.', true);
    return false;
  }
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(value);
      notify(label + ' copied');
      return true;
    } catch {}
  }
  try {
    const ta = document.createElement('textarea');
    ta.value = value;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand('copy');
    ta.remove();
    if (ok) {
      notify(label + ' copied');
      return true;
    }
  } catch {}
  notify('Could not copy ' + label.toLowerCase() + '; select and copy manually.', true);
  return false;
}

function normalizeOutreachGrant(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const id = String(raw.id || '');
  if (!id) return null;
  const agentId = String(raw.agent_id || raw.actor_id || '');
  const campaignId = String(raw.campaign_id || '');
  const audienceId = String(raw.audience_id || '');
  const senderId = String(raw.sender_id || '');
  const ag = agentId ? agentById(agentId) : null;
  const camp = campaignId ? outreachCampaignById(campaignId) : null;
  const aud = audienceId ? outreachAudienceById(audienceId) : null;
  const sender = senderId ? senderById(senderId) : null;
  const expiresAt = raw.expires_at || null;
  const revokedAt = raw.revoked_at || null;
  const rawStatus = raw.status ? String(raw.status).toLowerCase() : '';
  let status = rawStatus;
  if (!status) {
    if (revokedAt) status = 'revoked';
    else if (expiresAt && Date.parse(expiresAt) <= Date.now()) status = 'expired';
    else status = 'active';
  }
  const channel = String(raw.channel || sender?.channel || 'email').toLowerCase() === 'linkedin' ? 'linkedin' : 'email';
  const scope = String(raw.scope || 'campaign').toLowerCase() === 'standing' ? 'standing' : 'campaign';
  const dailyRaw = raw.max_new_contacts_per_day ?? raw.daily_limit;
  const budgetRaw = raw.total_budget ?? raw.total_limit;
  return {
    id,
    version: Number.isInteger(raw.version) ? raw.version : null,
    agent_id: agentId,
    agent_name: ag?.name || raw.agent || raw.agent_name || (agentId ? 'Client ' + agentId.slice(0, 8) : 'Unknown client'),
    campaign_id: campaignId,
    campaign_name: camp?.name || raw.campaign_name || (campaignId ? 'Campaign ' + campaignId.slice(0, 8) : 'Unknown campaign'),
    campaign_version: camp?.version ?? null,
    audience_id: audienceId || camp?.audience_id || '',
    audience_name: aud?.name || raw.audience_name || (audienceId ? 'Audience ' + audienceId.slice(0, 8) : 'Unknown audience'),
    audience_version: Number.isInteger(raw.audience_version) ? raw.audience_version : (aud?.version ?? null),
    sender_id: senderId,
    sender_name: sender?.name || raw.sender_name || (senderId ? 'Sender ' + senderId.slice(0, 8) : 'Unknown sender'),
    sender_address: sender?.address || raw.sender_address || null,
    channel,
    scope,
    status,
    max_new_contacts_per_day: Number.isInteger(dailyRaw) ? dailyRaw : DEFAULT_GRANT_DAILY_LIMIT,
    max_touches: Number.isInteger(raw.max_touches) ? raw.max_touches : null,
    total_budget: Number.isInteger(budgetRaw) ? budgetRaw : null,
    used_today: Number.isInteger(raw.used_today) ? raw.used_today : null,
    total_used: Number.isInteger(raw.total_used ?? raw.used_count) ? (raw.total_used ?? raw.used_count) : null,
    granted_by: raw.granted_by || raw.created_by || null,
    created_at: raw.created_at || null,
    updated_at: raw.updated_at || null,
    expires_at: expiresAt,
    revoked_at: revokedAt,
    revoked_by: raw.revoked_by || null,
    revoke_reason: raw.revoke_reason || null
  };
}

function normalizeOutreachEdition(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const id = String(raw.id || '');
  if (!id) return null;
  const countVal = raw.recipient_count ?? 0;
  const recipientCount = Number.isInteger(Number(countVal)) && Number(countVal) >= 0 ? Number(countVal) : 0;
  const status = String(raw.status ?? raw.delivery_status ?? 'pending_authorization').toLowerCase();
  const needsReview = status === 'pending_authorization';
  const scheduledAt = raw.scheduled_at ?? raw.edition_date ?? raw.created_at ?? null;
  return {
    id,
    topic: String(raw.topic || 'newsletter'),
    subject: String(raw.subject || '(No subject)'),
    heading: String(raw.heading || ''),
    preheader: String(raw.preheader || ''),
    body_text: String(raw.body_text ?? raw.body ?? ''),
    scheduled_at: scheduledAt,
    recipient_count: recipientCount,
    status,
    needs_review: needsReview,
    content_sha256: String(raw.content_sha256 || '')
  };
}

function normalizeOutreachInvitation(raw) {
  if (!raw || typeof raw !== 'object') return null;
  const id = String(raw.id || '');
  if (!id) return null;
  const contactId = raw.contact_id || '';
  const contact = contactId ? contactById(contactId) : null;
  const senderId = raw.sender_id || '';
  const sender = senderId ? senderById(senderId) : null;
  const rawLink = raw.linkedin_url || contact?.addresses?.linkedin || '';
  const safeUrl = safeLinkedinUrl(rawLink);
  const status = String(raw.status || 'prepared').toLowerCase();
  const needsReview = status === 'prepared';
  return {
    id,
    version: Number.isInteger(raw.version) ? raw.version : null,
    contact_id: contactId || null,
    contact,
    contact_name: raw.contact_name || contact?.name || 'LinkedIn contact',
    company: contact?.company || '',
    sender_id: senderId || null,
    sender_name: sender?.name || null,
    sender_address: sender?.address || null,
    linkedin_url: safeUrl,
    note_draft: String(raw.note_draft ?? ''),
    message_draft: String(raw.message_draft ?? ''),
    reason: String(raw.reason || ''),
    status,
    needs_review: needsReview,
    updated_at: raw.updated_at || null
  };
}

function outreachGrants() {
  const out = outreachState();
  return Array.isArray(out?.grants) ? out.grants.map(normalizeOutreachGrant).filter(Boolean) : [];
}

function outreachEditions() {
  const out = outreachState();
  return Array.isArray(out?.editions) ? out.editions.map(normalizeOutreachEdition).filter(Boolean) : [];
}

function outreachInvitations() {
  const out = outreachState();
  return Array.isArray(out?.invitations) ? out.invitations.map(normalizeOutreachInvitation).filter(Boolean) : [];
}

const outreachGrantById = id => outreachGrants().find(g => g.id === id) || null;
const outreachEditionById = id => outreachEditions().find(e => e.id === id) || null;
const outreachInvitationById = id => outreachInvitations().find(x => x.id === id) || null;

function outreachEditionStatusMeta(status) {
  switch (status) {
    case 'pending_authorization':
      return { label: 'Pending authorization', cls: 'hold' };
    case 'authorized':
      return { label: 'Authorized', cls: 'good' };
    case 'sending':
      return { label: 'Sending', cls: 'hold' };
    case 'completed':
      return { label: 'Completed', cls: 'good' };
    case 'cancelled':
      return { label: 'Cancelled', cls: 'muted' };
    default:
      return { label: humanize(status), cls: 'hold' };
  }
}

function outreachInvitationStatusMeta(status) {
  switch (status) {
    case 'prepared':
      return { label: 'Manual handoff', cls: 'hold' };
    case 'sent':
      return { label: 'Marked sent', cls: 'good' };
    case 'accepted':
      return { label: 'Accepted', cls: 'good' };
    case 'cancelled':
      return { label: 'Cancelled', cls: 'muted' };
    case 'expired':
      return { label: 'Expired', cls: 'muted' };
    default:
      return { label: humanize(status), cls: 'hold' };
  }
}

function buildGrantSaveArgs(formValues, existing = null) {
  if (existing) {
    return {
      id: existing.id,
      version: existing.version,
      expires_at: formValues.expires_at,
      max_new_contacts_per_day: formValues.max_new_contacts_per_day,
      max_touches: formValues.max_touches,
      total_budget: formValues.total_budget
    };
  }
  const args = {
    agent_id: formValues.agent_id,
    campaign_id: formValues.campaign_id,
    audience_version: formValues.audience_version,
    sender_id: formValues.sender_id,
    channel: formValues.channel,
    expires_at: formValues.expires_at,
    max_new_contacts_per_day: formValues.max_new_contacts_per_day,
    max_touches: formValues.max_touches,
    total_budget: formValues.total_budget
  };
  if (formValues.scope === 'standing') {
    args.scope = 'standing';
  }
  return args;
}

const AUTONOMY_MODES = [
  {
    id: 'review',
    label: 'Review',
    summary: 'You approve each outreach plan before it runs.',
  },
  {
    id: 'campaign',
    label: 'Campaign',
    summary: 'You approve one campaign, its audience and limits. The agent handles timing and copy.',
  },
  {
    id: 'autonomous',
    label: 'Autonomous',
    summary: 'The agent can run multiple campaigns for the same approved audience within shared limits.',
  }
];

function normalizeAutonomyMode(raw, sendMode = 'review') {
  const v = String(raw || '').trim().toLowerCase();
  if (v === 'review' || v === 'campaign' || v === 'autonomous') return v;
  if (sendMode === 'allow') return 'campaign';
  return 'review';
}

function agentHasExplicitAutonomyMode(ag) {
  const v = String(ag?.autonomy_mode || '').trim().toLowerCase();
  return v === 'review' || v === 'campaign' || v === 'autonomous';
}

function agentAutonomyMode(ag) {
  return normalizeAutonomyMode(ag?.autonomy_mode, ag?.send_mode);
}

function sendModeForAutonomy(mode) {
  return mode === 'campaign' || mode === 'autonomous' ? 'allow' : 'review';
}

function autonomyModeLabel(mode) {
  return { review: 'Review', campaign: 'Campaign', autonomous: 'Autonomous' }[mode] || humanize(mode);
}

function agentCanUseStandingGrants(ag) {
  return Boolean(ag && ag.enabled && ag.send_mode === 'allow' && agentAutonomyMode(ag) === 'autonomous');
}

function buildAgentSetPayload(ag, change) {
  const payload = {
    id: ag.id,
    enabled: Boolean(ag.enabled),
    can_write: Boolean(ag.can_write),
    can_publish: Boolean(ag.can_publish),
    send_mode: ag.send_mode || 'review'
  };
  const explicitAuto = agentHasExplicitAutonomyMode(ag) ? agentAutonomyMode(ag) : null;

  if (change.kind === 'autonomy_mode') {
    const mode = normalizeAutonomyMode(change.value, 'review');
    payload.send_mode = sendModeForAutonomy(mode);
    payload.autonomy_mode = mode;
    return payload;
  }
  if (change.kind === 'block_messaging') {
    if (change.value) {
      payload.send_mode = 'deny';
    } else {
      const restoreMode = agentAutonomyMode(ag);
      payload.send_mode = sendModeForAutonomy(restoreMode);
      payload.autonomy_mode = restoreMode;
    }
    return payload;
  }
  payload[change.field] = Boolean(change.value);
  if (payload.send_mode !== 'deny' && explicitAuto && sendModeForAutonomy(explicitAuto) === payload.send_mode) {
    payload.autonomy_mode = explicitAuto;
  }
  return payload;
}

function computeAgentEffectiveStatus(ag) {
  const out = outreachState();
  const savedMode = agentAutonomyMode(ag);
  const isBlocked = ag.send_mode === 'deny';
  const prospectsOn = Boolean(out?.prospects_enabled);
  const autonomyOn = out ? Boolean(out.autonomy_enabled) : false;
  const linkedinAuth = out ? Boolean(out.linkedin_authorized) : false;
  const restricted = isRestrictedLiveMode();
  const liveMode = isLiveTestMode();
  const liveSenders = S?.simulation?.live_senders ?? 0;
  const activeGrants = out ? outreachGrants().filter(g => g.agent_id === ag.id && g.status === 'active') : [];
  const campaignGrants = activeGrants.filter(g => g.scope !== 'standing');
  const standingGrants = activeGrants.filter(g => g.scope === 'standing');

  let statusChip;
  if (!ag.enabled) {
    statusChip = { label: 'Access disabled', cls: 'stop' };
  } else if (isBlocked) {
    statusChip = { label: 'Blocked (deny)', cls: 'stop' };
  } else if (ag.send_mode === 'review') {
    statusChip = { label: 'Review required', cls: '' };
  } else if (!ag.can_write) {
    statusChip = { label: autonomyModeLabel(savedMode) + ' · Write off', cls: 'hold' };
  } else if (out && !autonomyOn) {
    statusChip = { label: autonomyModeLabel(savedMode) + ' · Autonomy paused', cls: 'hold' };
  } else if (restricted) {
    statusChip = { label: savedMode === 'autonomous' ? 'Autonomous (restricted)' : 'Campaign (restricted)', cls: 'hold' };
  } else if (!liveMode) {
    statusChip = { label: autonomyModeLabel(savedMode) + ' · Delivery off', cls: 'hold' };
  } else if (prospectsOn && liveSenders === 0) {
    statusChip = { label: autonomyModeLabel(savedMode) + ' · No live sender', cls: 'hold' };
  } else if (out && activeGrants.length === 0) {
    statusChip = { label: autonomyModeLabel(savedMode) + ' · No active grant', cls: 'hold' };
  } else if (out && savedMode === 'autonomous' && standingGrants.length === 0) {
    statusChip = { label: 'Autonomous · Campaign grants only', cls: 'hold' };
  } else {
    statusChip = { label: autonomyModeLabel(savedMode) + ' · Active', cls: 'good' };
  }

  let summary;
  if (!ag.enabled) {
    summary = ag.name + ' cannot read or change this workspace. Existing MCP requests are rejected with 401.';
  } else {
    const modeSentence = isBlocked
      ? 'Messaging is independently blocked (send_mode: deny), so ' + ag.name + ' cannot request messages or use grants. Saved ' + autonomyModeLabel(savedMode) + ' preference stays inactive until unblocked.'
      : ag.send_mode === 'review'
        ? (liveMode
            ? 'You review every message, newsletter and outreach plan before delivery.'
            : 'You review every message, newsletter and outreach plan before recording.')
        : savedMode === 'autonomous'
          ? (prospectsOn
              ? 'Eligible for campaign grants and standing grants across campaigns for the same frozen audience, within owner caps.'
              : (restricted
                  ? 'Eligible for autonomous grants within server caps (restricted to approved test recipients on authorized senders).'
                  : 'Autonomous policy is saved (including standing grant eligibility), but external delivery is currently off.'))
          : (prospectsOn
              ? 'Eligible for single-campaign grants bound to one campaign and its frozen audience.'
              : (restricted
                  ? 'Eligible for campaign grants within server caps (restricted to approved test recipients on authorized senders).'
                  : 'Campaign policy is saved, but external delivery is currently off.'));
    const deliveryTail = prospectsOn
      ? (liveSenders > 0
          ? ' Live prospect outreach is enabled with ' + liveSenders + ' live sender' + (liveSenders === 1 ? '' : 's') + '.'
          : ' Live prospect outreach is enabled, but 0 live senders are enabled in Accounts & Unipile.')
      : (restricted
          ? ' Restricted live test mode is active: only explicitly authorized LinkedIn and email routes to server-approved test recipients can go live.'
          : ' External delivery is disabled in this workspace.');
    summary = ag.name + ' can read' + (ag.can_write ? ' and update' : '') + ' records. ' + modeSentence +
      (ag.can_publish ? ' Newsletter requests are allowed (owner authorization per edition).' : ' Newsletters are disabled.') +
      deliveryTail;
  }

  const warnings = [];
  if (!liveMode) {
    warnings.push({
      tone: 'warn',
      title: 'External delivery is disabled',
      text: 'This workspace is running in local simulation. Changing Review, Campaign or Autonomous updates agent policy only — nothing delivers externally.'
    });
  } else if (restricted) {
    warnings.push({
      tone: 'info',
      title: 'Prospect delivery is off (restricted live test)',
      text: 'Only approved test recipients can receive messages.'
    });
  } else if (out && !prospectsOn) {
    warnings.push({
      tone: 'warn',
      title: 'Prospect delivery is paused',
      text: 'The server prospect outreach switch is off. Choosing Campaign or Autonomous does not send prospect outreach until enabled on the server.'
    });
  } else if (prospectsOn && liveSenders === 0) {
    warnings.push({
      tone: 'warn',
      title: 'No live sender enabled',
      text: 'External delivery cannot run because 0 live senders are enabled in Accounts & Unipile.'
    });
  }

  if (out && !autonomyOn) {
    warnings.push({
      tone: 'warn',
      title: 'Autonomous grants paused on server',
      text: 'You still approve each plan until delegated delivery is enabled.'
    });
  }

  if (ag.enabled && !isBlocked && ag.send_mode === 'allow' && !ag.can_write) {
    warnings.push({
      tone: 'warn',
      title: 'Record changes (write access) is off',
      text: ag.name + ' cannot save outreach plans or use grants until Record changes is turned on.'
    });
  }

  if (out && autonomyOn && ag.enabled && !isBlocked && ag.send_mode === 'allow' && activeGrants.length === 0) {
    warnings.push({
      tone: 'info',
      title: 'No active grant issued',
      text: autonomyModeLabel(savedMode) + ' mode does not authorize sending on its own. Issue a grant in Outreach authority or approve plans individually in Inbox.'
    });
  }

  const linkedinText = linkedinAuth
    ? 'Human LinkedIn approval is required for each plan. Send invitations manually.'
    : 'LinkedIn is not authorized on the server. Human LinkedIn approval is required. Send manually on LinkedIn.';

  const deliveryFact = prospectsOn
    ? (liveSenders > 0 ? 'Live (' + liveSenders + ' enabled sender' + (liveSenders === 1 ? '' : 's') + ')' : 'Disabled (0 live senders)')
    : (restricted ? 'Restricted test (approved test recipients)' : 'Disabled (simulation)');

  const messagingFact = !ag.enabled
    ? 'Disabled (access off)'
    : isBlocked
      ? 'Blocked (send_mode: deny)'
      : ag.send_mode === 'review'
        ? 'Review (owner approves each)'
        : (savedMode === 'autonomous' ? 'Autonomous (standing-eligible)' : 'Campaign (per-campaign grants)');

  const linkedinFact = out
    ? (linkedinAuth ? 'Human approval · Server authorized' : 'Human approval · Not authorized')
    : 'Human approval · Invitations manual';

  const grantsFact = !out
    ? (ag.can_publish ? 'Newsletters allowed (owner review)' : 'Newsletters disabled')
    : !autonomyOn
      ? 'Paused (server switch off)'
      : isBlocked
        ? 'Inactive (messaging blocked)'
        : ag.send_mode === 'review'
          ? 'Not used in Review mode'
          : activeGrants.length
            ? campaignGrants.length + ' campaign · ' + standingGrants.length + ' standing'
            : 'None issued';

  return {
    savedMode,
    isBlocked,
    statusChip,
    summary,
    warnings,
    linkedinText,
    deliveryFact,
    messagingFact,
    linkedinFact,
    grantsFact,
    activeGrants,
    campaignGrants,
    standingGrants,
    hasOutreach: Boolean(out)
  };
}

function buildGrantRevokeArgs(grant) {
  return { id: grant.id, version: grant.version };
}

function buildNewsletterAuthorizeArgs(edition, approve = true) {
  return {
    id: edition.id,
    approve: Boolean(approve),
    content_sha256: edition.content_sha256
  };
}

function buildLinkedinInvitationRecordArgs(inv, status) {
  return { id: inv.id, version: inv.version, status };
}

function unipileCanEnable(s) {
  if (!s || s.provider !== 'unipile') return false;
  const { readiness } = unipileViewForSender(s);
  if (!readiness) return false;
  const blockers = Array.isArray(readiness.blockers) ? readiness.blockers : [];
  return (
    !blockers.includes('live_providers_disabled') && !blockers.includes('sender_route_not_authorized') &&
    Boolean(readiness.credentials_configured) &&
    Boolean(readiness.account_ready)
  );
}

function sanitizeLimitsForDisplay(val) {
  if (!val || typeof val !== 'object') return val;
  if (Array.isArray(val)) return val.map(sanitizeLimitsForDisplay);
  const hidden = new Set(['approved_recipients', 'allowed_recipients', 'test_recipients', 'recipient_allowlist', 'recipients']);
  const out = {};
  for (const [k, v] of Object.entries(val)) {
    if (!hidden.has(k.toLowerCase())) out[k] = sanitizeLimitsForDisplay(v);
  }
  return out;
}

function touchDeliveryCounts(touches) {
  let delivered = 0;
  let liveDelivered = 0;
  let unconfirmed = 0;
  let failed = 0;
  let held = 0;
  for (const t of (touches || [])) {
    if (t.delivery_status === 'simulated') delivered++;
    else if (t.delivery_status === 'delivered') { delivered++; liveDelivered++; }
    else if (['dispatching', 'simulated_accepted', 'accepted', 'unknown'].includes(t.delivery_status)) unconfirmed++;
    else if (t.delivery_status === 'failed') failed++;
    else if (!t.delivery_id && t.hold) held++;
  }
  return { delivered, liveDelivered, unconfirmed, failed, held, total: (touches || []).length };
}

function fmtTouchCounts(touches) {
  const c = touchDeliveryCounts(touches);
  const parts = [c.delivered + '/' + c.total + ' delivered' + (c.liveDelivered ? ' (' + c.liveDelivered + ' live)' : '')];
  if (c.unconfirmed) parts.push(c.unconfirmed + ' unconfirmed');
  if (c.failed) parts.push(c.failed + ' failed');
  if (c.held) parts.push(c.held + ' held');
  return parts.join(' · ');
}

function touchStatusMeta(t) {
  if (!t.delivery_id) {
    if (t.hold) return { label: 'Held · ' + humanize(t.hold), cls: 'hold', isDelivered: false };
    return { label: 'Scheduled', cls: '', isDelivered: false };
  }
  switch (t.delivery_status) {
    case 'delivered':
      return { label: 'Delivered (live)', cls: 'good', isDelivered: true };
    case 'accepted':
      return { label: 'Live accepted (unconfirmed)', cls: 'hold', isDelivered: false };
    case 'simulated':
      return { label: 'Simulated (confirmed)', cls: 'good', isDelivered: true };
    case 'simulated_accepted':
      return { label: isLiveTestMode() ? 'Simulated · Accepted (unconfirmed)' : 'Accepted (unconfirmed)', cls: 'hold', isDelivered: false };
    case 'dispatching':
      return { label: 'Dispatching', cls: 'hold', isDelivered: false };
    case 'unknown':
      return { label: 'Unknown outcome', cls: 'stop', isDelivered: false };
    case 'failed':
      return { label: t.delivery_resolved_at ? 'Failed (skipped)' : 'Failed', cls: 'stop', isDelivered: false };
    default:
      return { label: humanize(t.delivery_status || 'unconfirmed'), cls: 'hold', isDelivered: false };
  }
}

function actionStatusChip(a) {
  switch (a.status) {
    case 'delivered': return chip('Delivered (live)', 'good');
    case 'accepted': return chip('Live accepted (unconfirmed)', 'hold');
    case 'simulated': return chip('Simulated', 'good');
    case 'simulated_accepted': return chip(isLiveTestMode() ? 'Simulated · Accepted (unconfirmed)' : 'Accepted (unconfirmed)', 'hold');
    case 'dispatching': return chip('Dispatching', 'hold');
    case 'pending': return chip('Needs review', 'hold');
    case 'unknown': return chip('Unknown outcome', 'stop');
    case 'failed': return chip(a.delivery_resolved_at ? 'Failed (skipped)' : 'Failed', 'stop');
    case 'rejected': return chip(a.revision_feedback ? 'Changes requested' : 'Declined', a.revision_feedback ? 'hold' : 'stop');
    case 'cancelled': return chip('Cancelled', 'muted');
    default: return chip(humanize(a.status), 'hold');
  }
}

function findUnresolvedTouchByDeliveryId(deliveryId) {
  for (const p of (S?.plans || [])) {
    const t = (p.touches || []).find(x => x.delivery_id === deliveryId);
    if (!t || t.delivery_resolved_at || !['unknown', 'failed'].includes(t.delivery_status)) continue;
    const c = contactById(p.contact_id);
    const later = (p.touches || []).filter(x => x.due_at > t.due_at).length;
    return {
      id: t.id,
      delivery_id: t.delivery_id,
      contact: c?.name || t.recipient,
      recipient: t.recipient,
      subject: t.subject,
      channel: t.channel,
      state: t.delivery_status,
      reason: t.delivery_reason || t.delivery_status,
      later_touches: later
    };
  }
  return null;
}

function renderTouchExtras(t) {
  const openIssue = issueByTouchId(t.id);
  const unresolvedDelivery = Boolean(
    t.delivery_id &&
    (t.delivery_status === 'unknown' || t.delivery_status === 'failed') &&
    !t.delivery_resolved_at
  );
  const issueState = openIssue?.state || (unresolvedDelivery ? t.delivery_status : null);
  const issueDeliveryId = openIssue?.delivery_id || (unresolvedDelivery ? t.delivery_id : null);
  const isChecking = Boolean(openIssue?.checking || t.delivery_checking);
  const reason = t.delivery_reason || openIssue?.reason || '';
  const isBad = t.delivery_status === 'failed' || t.delivery_status === 'unknown';
  const reasonHtml = reason
    ? '<div class="touch-reason' + (isBad ? ' stop' : '') + '">Reason: ' + esc(humanize(reason)) +
        (t.delivery_attempts ? ' · ' + esc(t.delivery_attempts) + ' attempt' + (t.delivery_attempts === 1 ? '' : 's') : '') + '</div>'
    : '';

  let controls = '';
  if (issueDeliveryId && (issueState === 'unknown' || issueState === 'failed')) {
    if (isChecking) {
      controls = '<span class="meta">Asking the provider now · No resend occurs.</span>' +
        (openIssue ? navLink('openInboxItem:issue:' + openIssue.id, 'Open in Inbox') : '');
    } else {
      controls = (issueState === 'unknown'
          ? act('deliveryCheck:' + issueDeliveryId, 'Check again', 'btn sm', 'refresh') +
            act('openDeliveryResolve:' + issueDeliveryId + ':delivered', 'It arrived', 'btn sm', 'check')
          : '') +
        act('openDeliveryResolve:' + issueDeliveryId + ':not_delivered', 'Skip', 'btn sm') +
        act('openDeliveryResolve:' + issueDeliveryId + ':retry', 'Retry', 'btn sm pri', 'refresh') +
        (openIssue ? navLink('openInboxItem:issue:' + openIssue.id, 'Open in Inbox') : '');
    }
  } else if (openIssue) {
    controls = navLink('openInboxItem:issue:' + openIssue.id, 'Resolve in Inbox');
  } else if (t.delivery_id && (t.delivery_status === 'simulated_accepted' || t.delivery_status === 'accepted')) {
    controls = t.delivery_checking
      ? '<span class="meta">Checking provider confirmation · No resend occurs.</span>'
      : act('deliveryCheck:' + t.delivery_id, 'Check status', 'btn sm', 'refresh');
  }

  return reasonHtml + (controls ? '<div class="touch-actions">' + controls + '</div>' : '');
}
const goalForAgent = aid => S?.goals.find(g => g.actor_id === aid && g.status === 'active')
  || S?.goals.find(g => g.actor_id === aid) || null;

function sameIdSet(a, b) {
  const sa = new Set(a || []);
  const sb = new Set(b || []);
  if (sa.size !== sb.size) return false;
  for (const x of sa) if (!sb.has(x)) return false;
  return true;
}

function stableJson(v) {
  if (Array.isArray(v)) return '[' + v.map(stableJson).join(',') + ']';
  if (v && typeof v === 'object') {
    return '{' + Object.keys(v).sort().map(k => JSON.stringify(k) + ':' + stableJson(v[k])).join(',') + '}';
  }
  return JSON.stringify(v);
}

function hashCode(str) {
  let h = 0;
  const s = String(str || '');
  for (let i = 0; i < s.length; i++) h = ((h << 5) - h + s.charCodeAt(i)) | 0;
  return Math.abs(h);
}

function initials(name) {
  const parts = String(name || '?').trim().split(/\s+/).filter(Boolean);
  return (parts.slice(0, 2).map(x => x[0]).join('') || '?').toUpperCase();
}

function avatar(name, seed, size = '') {
  const cls = 'v' + (hashCode(seed || name) % 6);
  return '<span class="avatar ' + cls + ' ' + size + '" aria-hidden="true">' + esc(initials(name)) + '</span>';
}

function fmtShortTime(iso) {
  if (!iso) return '';
  const d = new Date(iso);
  if (!Number.isFinite(d.valueOf())) return '';
  const now = new Date();
  const sameDay = d.toDateString() === now.toDateString();
  if (sameDay) return d.toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit' });
  return d.toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
}

function fmtDateTime(iso) {
  if (!iso) return '—';
  const d = new Date(iso);
  if (!Number.isFinite(d.valueOf())) return String(iso);
  return d.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
}

function fmtToday() {
  return new Date().toLocaleDateString(undefined, { weekday: 'long', month: 'short', day: 'numeric' });
}

function humanize(v) {
  const s = String(v ?? '').replace(/[._-]+/g, ' ').trim();
  return s ? s[0].toUpperCase() + s.slice(1) : '';
}

function fmtWeekdays(days) {
  if (!Array.isArray(days) || !days.length) return 'Every day';
  if (days.length === 7) return 'Every day';
  if (days.join(',') === '1,2,3,4,5') return 'Mon–Fri';
  return days.map(d => WEEKDAYS[d] || d).join(', ');
}

function fmtSchedule(p) {
  const parts = [p.time_zone || 'UTC'];
  if (p.window_start && p.window_end) parts.push(p.window_start + '–' + p.window_end);
  parts.push(fmtWeekdays(p.weekdays));
  if (p.stop_at) parts.push('Stops ' + fmtDateTime(p.stop_at));
  return parts.join(' · ');
}

const act = (key, label, cls = 'link', ic = '', extra = '') =>
  '<button type="button" data-do="' + esc(key) + '" class="' + cls + '" ' + extra + '>' + (ic ? I(ic) : '') + label + '</button>';
const navLink = (key, label) => act(key, esc(label) + I('right'));
const tag = (text, cls = '') => '<span class="tag ' + cls + '">' + esc(text) + '</span>';
const chip = (text, cls = '') => '<span class="chip ' + cls + '">' + esc(text) + '</span>';
const chooser = (items, cur, action) =>
  '<div class="chooser" role="group">' + items.map((label, idx) =>
    '<button type="button" aria-pressed="' + (idx === cur) + '" data-do="' + action + ':' + idx + '">' + esc(label) + '</button>'
  ).join('') + '</div>';
const sectionHead = (title, right = '') => '<div class="section"><h2>' + esc(title) + '</h2>' + right + '</div>';
const scroller = () => matchMedia('(max-width:720px)').matches ? $('main') : document.scrollingElement;

function notify(text, failed = false) {
  clearTimeout(notifyTimer);
  const el = $('toast');
  el.textContent = text;
  el.className = failed ? 'failure' : '';
  notifyTimer = setTimeout(() => { el.textContent = ''; el.className = ''; }, failed ? 7000 : 3200);
}

// ---------- Networking & Auth ----------

function authConfig() {
  return fetch('/auth/config', { cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(8000) })
    .then(resp => resp.ok ? resp.json() : null).catch(() => null);
}

async function loginRequest(path, data) {
  return fetch('/auth/' + path, {
    cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(15000),
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(data)
  });
}

function showAccess(mode, error = '') {
  const email = emailEnabled && mode !== 'token';
  if (mode !== 'confirm') pendingCode = '';
  $('login').hidden = email;
  $('emailAccess').hidden = !email;
  $('useEmail').hidden = !emailEnabled;
  document.querySelector('.login-sim').hidden = emailEnabled;
  $('accessError').textContent = error;
  const signup = mode === 'signup';
  $('signupFields').hidden = !signup;
  $('companyName').required = signup;
  $('startTrial').hidden = !signupEnabled || !['signup','email'].includes(mode);
  $('startTrial').textContent = signup ? 'Already have a workspace? Sign in' : 'Start a free trial';
  $('emailLogin').hidden = mode !== 'email' && !signup;
  $('continueLogin').hidden = mode !== 'confirm';
  $('anotherEmail').hidden = signup || mode === 'email';
  $('useToken').hidden = mode !== 'email';
  const content = {
    signup: ['Create your workspace', 'Start a 14-day trial. Verify your email to get started. No card required.', 'emailAddress'],
    email: ['Sign in to Harksome', 'Enter your workspace email to receive a one-time link.', 'emailAddress'],
    sent: ['Check your inbox', 'If this email has access, a sign-in link will arrive shortly. It expires in 15 minutes. Wait a minute before requesting another.', 'anotherEmail'],
    confirm: ['Open your workspace', 'Continue to sign in to Harksome on this browser.', 'continueLogin']
  };
  const card=document.querySelector('.login-card');
  if (!email) {card.setAttribute('aria-label','Owner console'); $('token').focus(); return; }
  const [title, hint, focus] = content[mode];
  card.setAttribute('aria-label',title);
  $('emailTitle').textContent = title;
  $('emailHint').textContent = hint;
  $(focus).focus();
}

$('useEmail').onclick = $('anotherEmail').onclick = () => showAccess('email');
$('startTrial').onclick = () => showAccess($('signupFields').hidden ? 'signup' : 'email');
$('useToken').onclick = () => showAccess('token');
$('continueLogin').onclick = async () => {
  if (!pendingCode) return;
  $('continueLogin').disabled = $('anotherEmail').disabled = true;
  try {
    const result = await loginRequest('redeem', { code: pendingCode });
    pendingCode = '';
    if (!result.ok && !(result.status === 401 && (await authConfig())?.signed_in)) {
      showAccess('email', 'This link is expired or unavailable. Request a new one.');
      return;
    }
    token = Symbol();
    await refresh(false);
  } catch {
    $('accessError').textContent = 'Could not connect. Try again.';
  } finally {
    $('continueLogin').disabled = $('anotherEmail').disabled = false;
  }
};

const INK_LUM = (() => {
  const lin = v => (v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4));
  return 0.2126 * lin(0x17 / 255) + 0.7152 * lin(0x17 / 255) + 0.0722 * lin(0x19 / 255);
})();

function hexLuminance(hex) {
  const r = parseInt(hex.slice(1, 3), 16) / 255;
  const g = parseInt(hex.slice(3, 5), 16) / 255;
  const b = parseInt(hex.slice(5, 7), 16) / 255;
  const lin = v => (v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4));
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}

function contrastInkForHex(hex) {
  const lum = hexLuminance(hex);
  const inkRatio = (Math.max(lum, INK_LUM) + 0.05) / (Math.min(lum, INK_LUM) + 0.05);
  const whiteRatio = 1.05 / (lum + 0.05);
  return inkRatio >= whiteRatio ? '#171719' : '#ffffff';
}

function applyWorkspaceAccent(rawColor) {
  const root = document.documentElement.style;
  const props = ['--accent', '--accent-hover', '--accent-border', '--accent-soft', '--accent-tint', '--accent-line', '--accent-ink'];
  let c = String(rawColor || '').trim().toLowerCase();
  if (/^#[0-9a-f]{3}$/.test(c)) c = '#' + c[1] + c[1] + c[2] + c[2] + c[3] + c[3];
  if (!/^#[0-9a-f]{6}$/.test(c) || c === '#b63310') {
    props.forEach(p => root.removeProperty(p));
    return;
  }
  const lum = hexLuminance(c);
  root.setProperty('--accent', c);
  root.setProperty('--accent-hover', lum < 0.03 ? 'color-mix(in srgb, ' + c + ' 82%, #ffffff)' : 'color-mix(in srgb, ' + c + ' 84%, #171719)');
  root.setProperty('--accent-border', 'color-mix(in srgb, ' + c + ' 88%, #171719)');
  root.setProperty('--accent-soft', 'color-mix(in srgb, ' + c + ' 13%, #ffffff)');
  root.setProperty('--accent-tint', 'color-mix(in srgb, ' + c + ' 6%, #ffffff)');
  root.setProperty('--accent-line', 'color-mix(in srgb, ' + c + ' 32%, #ffffff)');
  root.setProperty('--accent-ink', contrastInkForHex(c));
}

function signOut(message = '') {
  window.CometMandates?.close();
  window.cometTenants?.reset();
  sessionStorage.removeItem('comet.workspace');
  selectedWorkspace = '';
  applyWorkspaceAccent('');
  token = '';
  reqSeq++;
  fetching = false;
  S = null;
  extraContacts.clear();
  rawSnapshot = '';
  page = 'Inbox';
  historyView = false;
  openKey = null;
  selectedPersonId = null;
  viewingPerson = false;
  peopleFilter = '';
  campaignTab = 0;
  selectedCampaignId = null;
  viewingCampaign = false;
  pipelineKind = 'deal';
  pipelineStage = '__all__';
  selectedRecordId = null;
  activityQuery = '';
  activityActor = '__all__';
  activityCategory = '__all__';
  settingsTab = 0;
  selectedAgentId = null;
  goBack = null;
  pendingPolicy = null;
  page = 'Inbox';
  historyView = false;
  openKey = null;
  selectedPersonId = null;
  viewingPerson = false;
  peopleFilter = '';
  campaignTab = 0;
  selectedCampaignId = null;
  viewingCampaign = false;
  pipelineKind = 'deal';
  pipelineStage = '__all__';
  selectedRecordId = null;
  activityQuery = '';
  activityActor = '__all__';
  activityCategory = '__all__';
  settingsTab = 0;
  selectedAgentId = null;
  grantFilter = 'active';
  inviteDraftOverrides = new Map();
  unipileAccountsBySender = new Map();
  unipileRaw = '';
  mailboxSetup = null;
  unipileErrors = new Map();
  issueErrors = new Map();
  activeHostedSession = null;
  sessionStorage.removeItem(STORAGE_KEY);
  closeDialog();
  $('shell').hidden = true;
  $('entry').hidden = false;
  $('main').replaceChildren();
  $('nav').replaceChildren();
  $('phone').replaceChildren();
  $('toast').textContent = '';
  $('token').value = '';
  document.title = 'Sign in · Harksome';
  showAccess(emailEnabled ? 'email' : 'token', message);
}

async function apiFetch(path, body = null, useKey = false) {
  const keyAtStart = token;
  const opts = {
    headers: cookieSession() ? { 'X-Comet-Console': '1' } : { Authorization: 'Bearer ' + keyAtStart },
    cache: 'no-store',
    redirect: 'error',
    signal: AbortSignal.timeout(15000)
  };
  if (selectedWorkspace) opts.headers['X-Comet-Workspace'] = selectedWorkspace;
  if (body !== null) {
    opts.method = 'POST';
    opts.headers['Content-Type'] = 'application/json';
    if (useKey) opts.headers['Idempotency-Key'] = (['ai_run','intelligence_run','ai_cancel','intelligence_stop','fit_save','credit_settings'].includes(body.name) && body.arguments?.request_id) || crypto.randomUUID();
    opts.body = JSON.stringify(body);
  }
  const resp = await fetch(path, opts);
  const json = await resp.json().catch(() => null);
  if (keyAtStart !== token) throw Error('Session changed.');
  if (resp.status === 401) {
    signOut(cookieSession() ? 'Your session ended. Sign in again.' : 'Check your token or request a new one.');
    throw Error('Unauthorized.');
  }
  if (resp.status === 403 && selectedWorkspace) {
    sessionStorage.removeItem('comet.workspace');
    location.reload();
    throw Error('Workspace no longer available.');
  }
  if (resp.status === 403) {
    signOut('Use an owner token to open the console. Agent tokens connect over MCP.');
    throw Error('Owner access required.');
  }
  if (!resp.ok || json === null || json.error) {
    const err = json?.error;
    throw Error(typeof err === 'string' ? err : (err?.message || 'Request failed (' + resp.status + ').'));
  }
  return json;
}

function isEditing() {
  return busy || $('pop').open || document.activeElement?.matches('input,select,textarea');
}

async function refresh(automatic = false) {
  if (!token) return;
  const seq = ++reqSeq;
  fetching = true;
  try {
    const next = await apiFetch('/api/console/state');
    if (seq !== reqSeq) return;
    if (!['contacts', 'records', 'goals', 'agents', 'senders', 'audiences', 'campaigns', 'plans', 'editions', 'actions', 'events'].every(k => Array.isArray(next[k]))) {
      throw Error('Unexpected workspace payload.');
    }
    const serialized = JSON.stringify(next);
    $('accessError').textContent = '';
    $('entry').hidden = true;
    $('shell').hidden = false;
    if (!cookieSession()) sessionStorage.setItem(STORAGE_KEY, token);
    $('token').value = '';
    if (automatic && (serialized === rawSnapshot || isEditing())) return;
    S = next;
    rawSnapshot = serialized;
    unipileAccountsBySender = new Map();
    unipileRaw = '';
  mailboxSetup = null;
    $('ownerName').textContent = S.actor || 'Workspace owner';
    $('ownerInitial').textContent = initials(S.actor || 'O');
    const current = S.tenant?.workspaces.find(w => w.id === S.workspace_id);
    $('workspaceLabel').textContent = current?.brand?.display_name || S.workspace || 'Workspace';
    applyWorkspaceAccent(current?.brand?.color || '');
    if (selectedPersonId && !loadedContactById(selectedPersonId) && extraContacts.has(selectedPersonId)) {
      await loadExtraContact(selectedPersonId).catch(() => { extraContacts.delete(selectedPersonId); });
    }
    ensureSelections();
    render();
    if (!automatic && !$('pop').open) resumeSupport();
  } catch (e) {
    if (seq !== reqSeq) return;
    if (S) notify('Refresh failed: ' + e.message, true);
    else if (token) signOut(e.message);
  } finally {
    if (seq === reqSeq || !token) fetching = false;
  }
}

async function loadExtraContact(contactId) {
  if (!token || !contactId) return null;
  const detail = await apiFetch('/api/console/contact/' + encodeURIComponent(contactId));
  if (detail?.contact?.id) extraContacts.set(detail.contact.id, detail);
  return detail;
}

function ensureSelections() {
  if (!S) return;
  if (!contactById(selectedPersonId)) {
    const sorted = sortedContacts('');
    selectedPersonId = sorted[0]?.id || null;
  }
  if (!campaignById(selectedCampaignId)) {
    selectedCampaignId = S.campaigns[0]?.id || null;
  }
  if (!agentById(selectedAgentId)) {
    selectedAgentId = S.agents[0]?.id || null;
  }
  if (selectedRecordId && !recordById(selectedRecordId)) {
    selectedRecordId = null;
  }
  if (!outreachState() && settingsTab === 3) {
    settingsTab = 0;
  }
  const activeInviteIds = new Set(outreachInvitations().filter(x => x.needs_review).map(x => x.id));
  for (const key of [...inviteDraftOverrides.keys()]) {
    if (!activeInviteIds.has(key)) inviteDraftOverrides.delete(key);
  }
}

async function loadUnipileAccounts(manual = false, forceRender = false) {
  if (!token || !S) return;
  const workspace = S.workspace_id, session = token;
  try {
    const res = await apiFetch('/api/command', { name: 'unipile_account_list', arguments: { limit: 100 } });
    if (!token) return;
    const rows = Array.isArray(res?.accounts) ? res.accounts : [];
    if (workspace !== S?.workspace_id || token !== session) return;
    const config = res?.self_service;
    mailboxSetup = (config?.enabled === true && config.configured === true &&
      config.hosted_auth_ready === true && config.credential_ref === 'env:UNIPILE_SELF_SERVICE')
      ? workspace : null;
    const serialized = JSON.stringify([rows, mailboxSetup]);
    const nextMap = new Map();
    for (const row of rows) {
      if (row?.sender_id) nextMap.set(row.sender_id, row);
    }
    unipileAccountsBySender = nextMap;
    if (manual || forceRender || serialized !== unipileRaw) {
      unipileRaw = serialized;
      if (page === 'Settings' && settingsTab === 1 && (forceRender || !isEditing())) render();
    }
    if (manual) notify('Unipile account status refreshed');
  } catch (e) {
    if (manual && token) notify('Could not refresh Unipile accounts: ' + e.message, true);
  }
}

async function refreshHostedAuthStatus(senderId) {
  if (!token || !senderId || busy) return;
  const dialogOpen = $('pop').open;
  const session = activeHostedSession && activeHostedSession.sender_id === senderId ? activeHostedSession : null;
  busy = true;
  const root = dialogOpen ? $('pop') : $('main');
  const buttons = [...root.querySelectorAll('button:not(:disabled)')];
  buttons.forEach(b => { b.disabled = true; });
  try {
    await refresh(false);
    if (!token) return;
    if (page === 'Settings' && settingsTab === 1) await loadUnipileAccounts(false, true);
    const detail = await apiFetch('/api/command', { name: 'unipile_account_get', arguments: { sender_id: senderId } });
    if (!token) return;
    const sessions = Array.isArray(detail?.recent_sessions) ? detail.recent_sessions : [];
    const matched = session?.session_id ? sessions.find(x => x.id === session.session_id) : (sessions[0] || null);
    const isOpen = Boolean(matched && !matched.completed_at && !matched.cancelled_at && Date.parse(matched.expires_at) > Date.now());
    const r = detail?.readiness || {};
    const blockers = Array.isArray(r.blockers) ? r.blockers : [];
    const liveLocked = !isLiveTestMode() && blockers.includes('live_providers_disabled');
    const statusEl = dialogOpen && $('pop').open ? $('hostedAuthStatus') : null;
    if ($('formError')) $('formError').textContent = '';

    if (matched?.completed_at) {
      if (statusEl) closeDialog();
      const prospectsLive = isProspectOutreachEnabled();
      notify(matched.flow_type === 'reconnect'
        ? 'Hosted Auth callback completed · Account reconnected.'
        : (liveLocked
            ? 'Hosted Auth callback completed · Account connected (live outreach stays locked off).'
            : (r.ready_for_delivery
                ? (prospectsLive
                    ? 'Hosted Auth callback completed · Account connected and ready for live delivery.'
                    : 'Hosted Auth callback completed · Account connected and ready for restricted live test.')
                : (!blockers.includes('live_providers_disabled') && r.credentials_configured && r.account_ready
                    ? (prospectsLive
                        ? 'Hosted Auth callback completed · Account verified and ready to enable for live delivery.'
                        : 'Hosted Auth callback completed · Account verified and ready to enable for restricted live test.')
                    : 'Hosted Auth callback completed · Account connected (sender stays disabled until enabled).'))));
      return;
    }
    if (matched?.cancelled_at) {
      const msg = 'Hosted Auth session was cancelled (callback failed or superseded). Close and start a new link if needed.';
      if (statusEl) {
        statusEl.className = 'notice danger';
        statusEl.textContent = msg;
      }
      notify(msg, true);
      return;
    }
    if (matched && Date.parse(matched.expires_at) <= Date.now()) {
      const msg = 'Hosted Auth session expired before callback completion. Close and start a new link.';
      if (statusEl) {
        statusEl.className = 'notice danger';
        statusEl.textContent = msg;
      }
      notify(msg, true);
      return;
    }
    if (isOpen) {
      const pendingMsg = 'Still awaiting authenticated Hosted Auth callback on /webhooks/unipile/hosted-auth. Complete authorization in Unipile and refresh again.';
      if (statusEl) {
        statusEl.className = 'notice';
        statusEl.textContent = pendingMsg;
      }
      notify('Still awaiting Hosted Auth callback.');
      return;
    }
    if (r.account_ready) {
      if (statusEl) closeDialog();
      const prospectsLive = isProspectOutreachEnabled();
      notify(liveLocked
        ? 'Unipile account is connected and ready (live outreach stays locked off).'
        : (r.ready_for_delivery
            ? (prospectsLive
                ? 'Unipile account is connected and ready for live delivery.'
                : 'Unipile account is connected and ready for restricted live test.')
            : (!blockers.includes('live_providers_disabled') && r.credentials_configured
                ? (prospectsLive
                    ? 'Unipile account is connected and ready to enable for live delivery.'
                    : 'Unipile account is connected and ready to enable for restricted live test.')
                : 'Unipile account is connected and ready (sender stays disabled until enabled).')));
      return;
    }
    const fallbackMsg = 'No completed Hosted Auth callback recorded yet. Start a new Hosted Auth link or refresh again after completion.';
    if (statusEl) {
      statusEl.className = 'notice';
      statusEl.textContent = fallbackMsg;
    }
    notify('Still awaiting Hosted Auth callback.');
  } catch (e) {
    if (!token) return;
    if ($('formError')) $('formError').textContent = e.message;
    else notify('Could not refresh Hosted Auth status: ' + e.message, true);
  } finally {
    busy = false;
    buttons.forEach(b => { if (b.isConnected) b.disabled = false; });
  }
}

async function runMutation(endpoint, payload, successText, afterFn, opts = {}) {
  if (busy) return;
  busy = true;
  const root = $('pop').open ? $('pop') : $('main');
  const buttons = [...root.querySelectorAll('button:not(:disabled)')];
  buttons.forEach(b => { b.disabled = true; });
  const disableUntilSettled = btn => {
    if (!btn || btn.disabled) return;
    btn.disabled = true;
    buttons.push(btn);
  };
  try {
    const result = await apiFetch(endpoint, payload, true);
    if (!token) return;
    if (!opts.keepDialog) closeDialog();
    if (afterFn) afterFn(result, disableUntilSettled);
    if (successText) notify(typeof successText === 'function' ? successText(result) : successText);
    await refresh(false);
    if (page === 'Settings' && settingsTab === 1) await loadUnipileAccounts(false, true);
    return result;
  } catch (e) {
    if (!token) return;
    if (opts.onError) opts.onError(e);
    if ($('formError')) $('formError').textContent = e.message;
    else notify(e.message, true);
  } finally {
    busy = false;
    buttons.forEach(b => { if (b.isConnected) b.disabled = false; });
  }
}

function sendCommand(name, args, successText, afterFn, opts = {}) {
  return runMutation('/api/command', { name, arguments: args }, successText, afterFn, opts);
}

// ---------- Inbox Data Model ----------

function actionEligibilityError(a) {
  const c = a.contact || contactById(a.contact_id);
  const ag = agentById(a.actor_id);
  if (!c) return 'Contact is no longer available.';
  if (c.suppressed) return c.name + ' is suppressed (Do not contact).';
  if (c.version !== a.contact_version) return 'Contact details changed after this draft was created.';
  if (c.email !== a.recipient) return 'Contact email changed after this draft was created.';
  if (!ag || !ag.enabled) return (a.agent || 'This client') + ' does not currently have workspace access enabled.';
  if (ag.send_mode !== 'review') return (a.agent || 'This client') + ' is no longer in Review mode.';
  const ageMs = Date.now() - Date.parse(a.created_at);
  if (Number.isFinite(ageMs) && ageMs > 24 * 60 * 60 * 1000) return 'This draft is older than the 24-hour approval window.';
  return null;
}

function planApprovalBlocker(p) {
  const c = p.contact || contactById(p.contact_id);
  const aud = audienceById(p.audience_id);
  const ag = agentById(p.actor_id);
  if (!c) return 'Contact is unavailable.';
  if (c.suppressed) return c.name + ' is suppressed (Do not contact).';
  if (c.version !== p.contact_version) return c.name + ' changed since this plan was saved (v' + p.contact_version + ' vs current v' + c.version + '). Save a new plan version before approval.';
  const activeMember = p.audience_member_active !== undefined ? p.audience_member_active : (!aud || aud.contact_ids.includes(p.contact_id));
  if (!activeMember) return c.name + ' is no longer active in audience “' + (p.audience_name || aud?.name || 'audience') + '”.';
  if (!ag || !ag.enabled || ag.send_mode === 'deny') return (p.agent || 'The author') + ' is disabled or blocked from messaging.';
  if (!p.touches.length) return 'This plan has no touches to approve.';
  const disabledTouch = p.touches.find(t => !t.delivery_id && senderById(t.sender_id) && !senderById(t.sender_id).enabled);
  if (disabledTouch) {
    const s = senderById(disabledTouch.sender_id);
    return 'Sender “' + (s?.name || 'unknown') + '” is disabled. Enable the sender or revise the plan.';
  }
  return null;
}

function inboxItems() {
  if (!S) return [];
  const items = [];

  for (const a of S.actions) {
    if (a.edition_id || a.touch_id) continue;
    const c = a.contact || contactById(a.contact_id);
    const needsReview = a.status === 'pending';
    let statusLabel = '';
    let statusClass = '';
    if (a.status === 'delivered') { statusLabel = 'Delivered (live)'; statusClass = ''; }
    else if (a.status === 'accepted') { statusLabel = 'Live accepted'; statusClass = 'hold'; }
    else if (a.status === 'simulated') { statusLabel = isLiveTestMode() ? 'Simulated' : 'Approved'; statusClass = ''; }
    else if (a.status === 'simulated_accepted') { statusLabel = 'Simulated (accepted)'; statusClass = 'hold'; }
    else if (a.status === 'dispatching') { statusLabel = 'Dispatching'; statusClass = 'hold'; }
    else if (a.status === 'unknown') { statusLabel = 'Unknown outcome'; statusClass = 'stop'; }
    else if (a.status === 'failed') { statusLabel = 'Failed'; statusClass = 'stop'; }
    else if (a.status === 'rejected' && a.revision_feedback) { statusLabel = 'Changes requested'; statusClass = 'hold'; }
    else if (a.status === 'rejected') { statusLabel = 'Declined'; statusClass = 'stop'; }
    else if (a.status === 'cancelled') { statusLabel = 'Cancelled'; statusClass = 'muted'; }
    items.push({
      key: 'action:' + a.id,
      type: 'action',
      needsReview,
      sortTime: a.created_at,
      title: c?.name || a.recipient,
      subtitle: (c?.company ? c.company + ' · ' : '') + a.subject,
      openSubtitle: (c?.company ? c.company + ' · ' : '') + a.recipient,
      statusLabel,
      statusClass,
      raw: a
    });
  }

  const outreachEdIds = new Set(outreachEditions().map(e => e.id));

  for (const e of S.editions) {
    if (outreachEdIds.has(e.id)) continue;
    const pending = e.counts?.pending || 0;
    const simulated = e.counts?.simulated || 0;
    const delivered = e.counts?.delivered || 0;
    const accepted = e.counts?.accepted || 0;
    const rejected = e.counts?.rejected || 0;
    const total = e.counts?.total || e.recipients.length;
    const needsReview = pending > 0;
    let statusLabel = '';
    let statusClass = '';
    if (!needsReview) {
      if (e.revision_feedback && rejected > 0 && simulated === 0 && delivered === 0 && accepted === 0) {
        statusLabel = 'Changes requested'; statusClass = 'hold';
      } else if (delivered > 0 && delivered === total) {
        statusLabel = 'Delivered (live)'; statusClass = '';
      } else if (delivered > 0 || accepted > 0) {
        statusLabel = [
          delivered ? delivered + ' live delivered' : '',
          accepted ? accepted + ' live accepted' : '',
          simulated ? simulated + ' simulated' : ''
        ].filter(Boolean).join(' · ');
        statusClass = accepted > 0 && delivered === 0 ? 'hold' : '';
      } else if (simulated > 0 && simulated === total) {
        statusLabel = isLiveTestMode() ? 'Simulated' : 'Approved'; statusClass = '';
      } else if (simulated > 0) {
        statusLabel = isLiveTestMode() ? simulated + ' simulated' : simulated + ' approved'; statusClass = '';
      } else if (rejected > 0) {
        statusLabel = 'Declined'; statusClass = 'stop';
      } else {
        statusLabel = 'Cancelled'; statusClass = 'muted';
      }
    }
    items.push({
      key: 'edition:' + e.id,
      type: 'edition',
      needsReview,
      sortTime: e.created_at,
      title: humanize(e.topic),
      subtitle: 'Newsletter · ' + (pending || total) + ' subscriber' + ((pending || total) === 1 ? '' : 's'),
      openSubtitle: 'Newsletter · ' + total + ' subscriber' + (total === 1 ? '' : 's') + (pending ? ' (' + pending + ' pending)' : ''),
      statusLabel,
      statusClass,
      raw: e
    });
  }

  for (const p of S.plans) {
    const camp = campaignById(p.campaign_id);
    const campStatus = p.campaign_status || camp?.status;
    const campName = p.campaign_name || camp?.name || 'Campaign';
    const c = p.contact || contactById(p.contact_id);
    const reviewable = ['active', 'paused'].includes(p.status) && campStatus && !['completed', 'cancelled'].includes(campStatus);
    const needsReview = Boolean(reviewable && (p.approval === 'pending' || p.approval === 'invalidated') && p.touches.length > 0);
    if (!needsReview && !p.touches.length && p.approval === 'pending') continue;
    let statusLabel = '';
    let statusClass = '';
    if (p.approval === 'approved') { statusLabel = 'Approved'; statusClass = ''; }
    else if (p.approval === 'invalidated') { statusLabel = 'Re-approval needed'; statusClass = 'hold'; }
    else if (p.approval === 'rejected') {
      const hasRev = p.revision_feedback && Number(p.revision_feedback.version) === p.version;
      statusLabel = hasRev ? 'Changes requested' : 'Declined';
      statusClass = hasRev ? 'hold' : 'stop';
    } else if (p.status === 'cancelled') { statusLabel = 'Cancelled'; statusClass = 'muted'; }
    else if (p.status === 'completed') { statusLabel = 'Completed'; statusClass = ''; }
    else if (p.status === 'stopped') { statusLabel = 'Stopped'; statusClass = 'hold'; }
    items.push({
      key: 'plan:' + p.id,
      type: 'plan',
      needsReview,
      sortTime: p.updated_at,
      title: c?.name || 'Contact',
      subtitle: campName + ' · ' + p.touches.length + ' touch' + (p.touches.length === 1 ? '' : 'es'),
      openSubtitle: campName + ' · Plan v' + p.version + (c?.email ? ' · ' + c.email : ''),
      statusLabel,
      statusClass,
      raw: p
    });
  }

  for (const x of deliveryIssues()) {
    const camp = campaignById(x.campaign_id);
    const stateLabel = x.state === 'not_sent' ? 'Held' : (x.state === 'unknown' ? 'Unknown outcome' : 'Delivery failed');
    items.push({
      key: 'issue:' + x.id,
      type: 'issue',
      needsReview: true,
      sortTime: x.since || x.due_at,
      title: x.contact || x.recipient,
      subtitle: stateLabel + ' · ' + humanize(x.reason || x.state) + (x.subject ? ' · ' + x.subject : ''),
      openSubtitle: (camp?.name ? camp.name + ' · ' : '') + humanize(x.channel) + ' · ' + x.recipient,
      statusLabel: stateLabel,
      statusClass: x.state === 'not_sent' ? 'hold' : 'stop',
      raw: x
    });
  }

  for (const ed of outreachEditions()) {
    const st = outreachEditionStatusMeta(ed.status);
    const dateLabel = ed.scheduled_at ? fmtEditionDate(ed.scheduled_at) : '';
    const countText = ed.recipient_count + ' recipient' + (ed.recipient_count === 1 ? '' : 's');
    items.push({
      key: 'outreach_edition:' + ed.id,
      type: 'outreach_edition',
      needsReview: ed.needs_review,
      sortTime: ed.scheduled_at,
      title: ed.subject,
      subtitle: 'Newsletter · ' + humanize(ed.topic) + ' · ' + countText + (dateLabel ? ' · ' + dateLabel : ''),
      openSubtitle: humanize(ed.topic) + ' · ' + countText + (dateLabel ? ' · ' + dateLabel : ''),
      statusLabel: st.label,
      statusClass: st.cls === 'good' ? '' : st.cls,
      raw: ed
    });
  }

  for (const inv of outreachInvitations()) {
    const st = outreachInvitationStatusMeta(inv.status);
    items.push({
      key: 'outreach_invite:' + inv.id,
      type: 'outreach_invite',
      needsReview: inv.needs_review,
      sortTime: inv.updated_at,
      title: inv.contact_name,
      subtitle: 'LinkedIn invitation (manual handoff)' + (inv.company ? ' · ' + inv.company : ''),
      openSubtitle: 'Manual LinkedIn handoff' + (inv.company ? ' · ' + inv.company : '') + (inv.version !== null ? ' · v' + inv.version : ''),
      statusLabel: st.label,
      statusClass: st.cls === 'good' ? '' : st.cls,
      raw: inv
    });
  }

  items.sort((a, b) => Date.parse(b.sortTime || 0) - Date.parse(a.sortTime || 0));
  return items;
}

const todoCount = () => inboxItems().filter(x => x.needsReview).length;

// ---------- Event Interpretation (Activity) ----------

function describeEvent(e) {
  const d = e.detail || {};
  const c = contactById(e.contact_id);
  const who = c ? c.name : '';
  const k = e.kind || '';
  const clip = (txt, n = 140) => {
    const s = String(txt || '').trim();
    return s.length > n ? s.slice(0, n - 1) + '…' : s;
  };

  switch (k) {
    case 'message.pending':
      return { icon: 'mail', cat: 'messages', title: 'Drafted email' + (who ? ' to ' + who : ''), summary: d.subject ? '“' + d.subject + '” · Awaiting owner review' : 'Awaiting owner review' };
    case 'message.simulated':
      return { icon: 'mail', cat: 'messages', title: 'Simulated email' + (who ? ' to ' + who : ''), summary: (d.subject ? '“' + d.subject + '” · ' : '') + 'Simulation recorded. No email sent.' };
    case 'message.approved': {
      const outcome = d.status === 'delivered'
        ? 'Live delivery confirmed.'
        : d.status === 'accepted'
          ? 'Accepted by live provider (unconfirmed).'
          : (d.status === 'simulated' || !isLiveTestMode())
            ? 'Simulation recorded. No email sent.'
            : 'Approved.';
      return { icon: 'check', cat: 'messages', title: 'Approved email' + (who ? ' to ' + who : ''), summary: (d.subject ? '“' + d.subject + '” · ' : '') + outcome };
    }
    case 'message.delivered':
      return { icon: 'check', cat: 'messages', title: 'Delivered message' + (who ? ' to ' + who : ''), summary: (d.subject ? '“' + d.subject + '” · ' : '') + 'Live delivery confirmed.' };
    case 'message.accepted':
      return { icon: 'mail', cat: 'messages', title: 'Provider accepted message' + (who ? ' to ' + who : ''), summary: (d.subject ? '“' + d.subject + '” · ' : '') + 'Live accepted (unconfirmed).' };
    case 'message.rejected':
      return { icon: 'x', cat: 'messages', title: 'Declined email' + (who ? ' to ' + who : ''), summary: (d.subject ? '“' + d.subject + '” · ' : '') + 'No email was sent.' };
    case 'message.cancelled':
      return { icon: 'stop', cat: 'messages', title: 'Cancelled pending message' + (who ? ' for ' + who : ''), summary: 'Superseded by a contact, reply or permission change.' };
    case 'message.revision_requested':
      return { icon: 'edit', cat: 'messages', title: 'Requested changes' + (d.subject ? ' to “' + d.subject + '”' : ''), summary: clip(d.feedback) };
    case 'message.inbound':
      return { icon: 'mail', cat: 'messages', title: 'Received reply' + (who ? ' from ' + who : ''), summary: (d.body ? '“' + clip(d.body) + '”' : '') + (d.source ? ' · ' + d.source : '') };
    case 'newsletter.requested':
      return { icon: 'news', cat: 'messages', title: 'Queued newsletter' + (d.topic ? ' (' + d.topic + ')' : '') + (who ? ' for ' + who : ''), summary: 'Status: ' + humanize(d.status || 'pending') };
    case 'newsletter.edition':
      return { icon: 'news', cat: 'messages', title: 'Created newsletter edition for ' + humanize(d.topic || 'topic'), summary: (d.recipients || 0) + ' eligible recipient(s) · ' + humanize(d.status || 'pending') };
    case 'newsletter.revision_requested':
      return { icon: 'edit', cat: 'messages', title: 'Requested changes to newsletter “' + (d.subject || d.topic || '') + '”', summary: clip(d.feedback) };
    case 'newsletter.authorized':
      return { icon: 'check', cat: 'messages', title: 'Authorized newsletter edition' + (d.topic ? ' (' + humanize(d.topic) + ')' : ''), summary: (d.recipient_count != null ? d.recipient_count + ' exact recipient(s) · ' : '') + humanize(d.status || 'authorized') };
    case 'grant.saved': {
      const ag = agentById(d.agent_id || d.actor_id)?.name;
      const daily = d.max_new_contacts_per_day ?? d.daily_limit;
      const budget = d.total_budget ?? d.total_limit;
      const scopeLabel = d.scope === 'standing' ? 'Standing scope' : (d.scope === 'campaign' ? 'Campaign scope' : '');
      return { icon: 'shield', cat: 'settings', title: 'Saved outreach grant' + (ag ? ' for ' + ag : ''), summary: [scopeLabel, d.channel ? humanize(d.channel) : '', daily != null ? daily + '/day' : '', budget != null ? budget + ' total' : ''].filter(Boolean).join(' · ') };
    }
    case 'grant.revoked': {
      const ag = agentById(d.agent_id || d.actor_id)?.name;
      return { icon: 'stop', cat: 'settings', title: 'Revoked outreach grant' + (ag ? ' for ' + ag : ''), summary: clip(d.reason || 'Grant revoked by owner.') };
    }
    case 'linkedin.invitation_recorded':
    case 'linkedin.invitation_sent':
    case 'linkedin.invitation_cancelled':
      return { icon: 'People', cat: 'messages', title: 'Recorded manual LinkedIn invitation' + (who ? ' for ' + who : ''), summary: 'Status: ' + humanize(d.status || (k.endsWith('cancelled') ? 'cancelled' : 'sent')) + ' · Manual owner action' };
    case 'plan.saved': {
      const camp = campaignById(d.campaign_id);
      return { icon: 'Campaigns', cat: 'campaigns', title: 'Saved outreach plan v' + (d.version || '?') + (who ? ' for ' + who : ''), summary: (camp ? camp.name + ' · ' : '') + humanize(d.status) + ' · Approval: ' + humanize(d.approval) + (d.touches != null ? ' · ' + d.touches + ' touch(es)' : '') };
    }
    case 'plan.approved':
      return { icon: 'check', cat: 'campaigns', title: 'Approved outreach plan v' + (d.version || '?') + (who ? ' for ' + who : ''), summary: 'Exact plan version approved.' };
    case 'plan.rejected':
      return { icon: 'x', cat: 'campaigns', title: 'Declined outreach plan v' + (d.version || '?') + (who ? ' for ' + who : ''), summary: 'A new plan version is needed before approval.' };
    case 'plan.approval_invalidated':
      return { icon: 'alert', cat: 'campaigns', title: 'Invalidated plan approval' + (who ? ' for ' + who : ''), summary: 'Reason: ' + (d.reason || 'Underlying state changed') };
    case 'plan.revision_requested':
      return { icon: 'edit', cat: 'campaigns', title: 'Requested changes to outreach plan v' + (d.version || '?') + (who ? ' for ' + who : ''), summary: clip(d.feedback) };
    case 'plan.stopped':
      return { icon: 'stop', cat: 'campaigns', title: 'Stopped outreach plan v' + (d.version || '?') + (who ? ' for ' + who : ''), summary: d.reason ? 'Reason: ' + humanize(d.reason) : 'Stopped automatically.' };
    case 'plan.completed':
      return { icon: 'check', cat: 'campaigns', title: 'Completed outreach plan v' + (d.version || '?') + (who ? ' for ' + who : ''), summary: 'All planned touches finished.' };
    case 'delivery.accepted':
      return d.status === 'accepted'
        ? { icon: 'mail', cat: 'messages', title: 'Live provider accepted touch' + (who ? ' for ' + who : ''), summary: 'Status: Live accepted (unconfirmed) · Awaiting delivery confirmation.' }
        : { icon: 'mail', cat: 'messages', title: 'Provider accepted touch' + (who ? ' for ' + who : ''), summary: 'Status: ' + humanize(d.status || 'simulated_accepted') + ' · Simulation only.' };
    case 'delivery.confirmed':
      return d.status === 'delivered'
        ? { icon: 'check', cat: 'messages', title: 'Live delivery confirmed' + (who ? ' for ' + who : ''), summary: (d.reason ? d.reason + ' · ' : '') + 'Live delivery confirmed.' }
        : { icon: 'check', cat: 'messages', title: 'Delivery confirmed' + (who ? ' for ' + who : ''), summary: (d.reason ? d.reason + ' · ' : '') + 'Simulation recorded.' };
    case 'delivery.failed':
      return { icon: 'alert', cat: 'messages', title: 'Delivery failed' + (who ? ' for ' + who : ''), summary: d.reason ? humanize(d.reason) : 'Message did not arrive.' };
    case 'delivery.unknown':
      return { icon: 'alert', cat: 'messages', title: 'Delivery outcome unknown' + (who ? ' for ' + who : ''), summary: d.reason ? humanize(d.reason) : 'Owner decision required before retrying.' };
    case 'delivery.held':
      return { icon: 'clock', cat: 'messages', title: 'Touch held' + (who ? ' for ' + who : ''), summary: d.reason ? humanize(d.reason) : 'Waiting before dispatch.' };
    case 'delivery.retry':
      return { icon: 'refresh', cat: 'messages', title: 'Queued delivery retry' + (who ? ' for ' + who : ''), summary: d.reason || 'Retry scheduled.' };
    case 'delivery.check_requested':
      return { icon: 'refresh', cat: 'messages', title: 'Requested delivery status check' + (who ? ' for ' + who : ''), summary: 'Asking provider without resending.' };
    case 'message.bounced':
      return { icon: 'alert', cat: 'messages', title: 'Message bounced' + (who ? ' for ' + who : ''), summary: d.reason || 'Recorded bounce event.' };
    case 'contact.opted_out':
      return { icon: 'stop', cat: 'people', title: (who || 'Contact') + ' opted out', summary: (d.reason || d.opt_out_reason) ? 'Reason: ' + (d.reason || d.opt_out_reason) : 'Contact suppressed and plans stopped.' };
    case 'inbound.unmatched':
      return { icon: 'alert', cat: 'messages', title: 'Unmatched inbound webhook', summary: (d.reason || d.association_status) ? humanize(d.reason || d.association_status) : 'Could not associate inbound message.' };
    case 'campaign.saved':
      return { icon: 'Campaigns', cat: 'campaigns', title: 'Updated campaign “' + (d.name || 'Campaign') + '”', summary: 'Status: ' + humanize(d.status) + ' · v' + (d.version || '?') };
    case 'audience.saved':
      return { icon: 'People', cat: 'campaigns', title: 'Saved audience “' + (d.name || 'Audience') + '”', summary: (d.contacts ?? 0) + ' active member(s) · v' + (d.version || '?') };
    case 'sender.saved':
      return { icon: 'plug', cat: 'settings', title: 'Saved sender account “' + (d.name || 'Sender') + '”', summary: humanize(d.channel) + ' · ' + (d.enabled ? 'Enabled' : 'Disabled') + (d.daily_limit != null ? ' · Limit ' + d.daily_limit + '/24h' : '') + ' · v' + (d.version || '?') };
    case 'unipile.connect_started':
      return { icon: 'plug', cat: 'settings', title: 'Started Unipile Hosted Auth connect', summary: humanize(d.channel || 'account') + (d.expires_at ? ' · Expires ' + fmtDateTime(d.expires_at) : '') };
    case 'unipile.reconnect_started':
      return { icon: 'refresh', cat: 'settings', title: 'Started Unipile Hosted Auth reconnect', summary: (d.provider_account_id ? 'Account ' + d.provider_account_id + ' · ' : '') + humanize(d.channel || 'account') };
    case 'unipile.account_connected':
      return {
        icon: 'check',
        cat: 'settings',
        title: 'Connected Unipile account',
        summary: (d.provider_type ? d.provider_type + ' · ' : '') + 'Status: ' + humanize(d.status || 'ok') +
          (isLiveTestMode() ? ' · Account verified (stays disabled until enabled by owner).' : ' · Live outreach stays locked off.')
      };
    case 'unipile.account_imported':
      return {
        icon: 'check',
        cat: 'settings',
        title: 'Imported existing Unipile account',
        summary: (d.provider_type ? d.provider_type + ' · ' : '') + 'Status: ' + humanize(d.status || 'ok') +
          (isLiveTestMode() ? ' · Account verified (stays disabled until enabled by owner).' : ' · Live outreach stays locked off.')
      };
    case 'unipile.connect_failed':
      return { icon: 'alert', cat: 'settings', title: 'Unipile Hosted Auth failed', summary: (d.reason || d.status) ? humanize(d.reason || d.status) : 'Hosted Auth did not complete.' };
    case 'unipile.account_status_mismatch':
      return { icon: 'alert', cat: 'settings', title: 'Unipile account status mismatch', summary: (d.reason || d.provider_status) ? humanize(d.reason || d.provider_status) : 'Ignored mismatched provider status webhook.' };
    case 'unipile.account_reconnected':
      return { icon: 'check', cat: 'settings', title: 'Reconnected Unipile account', summary: (d.provider_type ? d.provider_type + ' · ' : '') + 'Status: ' + humanize(d.status || 'ok') };
    case 'unipile.account_synced':
      return { icon: 'refresh', cat: 'settings', title: 'Synced Unipile account status', summary: 'Status: ' + humanize(d.status || 'unknown') + (d.provider_status ? ' (' + d.provider_status + ')' : '') };
    case 'unipile.account_disconnected':
      return { icon: 'stop', cat: 'settings', title: 'Disconnected Unipile account', summary: 'Status: ' + humanize(d.status || 'disconnected') + (d.remote_outcome ? ' · Remote: ' + humanize(d.remote_outcome) : '') };
    case 'unipile.account_status_changed':
      return { icon: 'alert', cat: 'settings', title: 'Unipile account status changed', summary: 'Status: ' + humanize(d.status || 'unknown') + (d.provider_status ? ' (' + d.provider_status + ')' : '') };
    case 'contact.created':
      return { icon: 'People', cat: 'people', title: 'Added ' + (d.name || who || 'a person'), summary: d.source ? 'Source: ' + d.source : 'Created contact record' };
    case 'contact.updated':
      return { icon: 'People', cat: 'people', title: 'Updated ' + (d.name || who || 'contact'), summary: (d.suppressed ? 'Marked Do not contact · ' : '') + 'v' + (d.version || '?') };
    case 'contact.address_changed':
      return { icon: 'plug', cat: 'people', title: 'Updated ' + humanize(d.channel) + ' address' + (who ? ' for ' + who : ''), summary: 'Contact moved to v' + (d.version || '?') + '; pending approvals cancelled.' };
    case 'memory.added':
      return { icon: 'note', cat: 'people', title: 'Recorded ' + (d.category || 'note') + (who ? ' for ' + who : ''), summary: clip(d.text) + (d.source ? ' · Source: ' + d.source : '') };
    case 'subscription.changed':
      return { icon: 'news', cat: 'people', title: (d.subscribed ? 'Opted in ' : 'Unsubscribed ') + (who || 'contact') + ' — ' + humanize(d.topic), summary: d.evidence ? 'Evidence: ' + clip(d.evidence) : '' };
    case 'record.created':
    case 'record.updated':
      return { icon: 'Pipeline', cat: 'pipeline', title: (k === 'record.created' ? 'Created ' : 'Updated ') + (d.kind || 'record') + ' “' + (d.title || '') + '”', summary: (d.stage ? 'Stage: ' + d.stage + ' · ' : '') + 'v' + (d.version || '?') };
    case 'goal.saved':
      return { icon: 'Goals', cat: 'settings', title: 'Saved goal “' + (d.title || 'Goal') + '”', summary: 'Status: ' + humanize(d.status || 'active') };
    case 'agent.permissions':
      return { icon: 'shield', cat: 'settings', title: 'Updated permissions for ' + (d.name || 'client'), summary: (d.enabled ? 'Access on' : 'Access off') + ' · Write: ' + (d.can_write ? 'on' : 'off') + ' · Newsletters: ' + (d.can_publish ? 'on' : 'off') + ' · Outreach: ' + modeLabel(d.send_mode, d.autonomy_mode || null) };
    case 'agent.delegated': {
      const adm = agentById(d.admin_id)?.name || d.admin_id;
      const tgt = agentById(d.agent_id)?.name || d.agent_id;
      return { icon: 'shield', cat: 'settings', title: 'Granted delegated admin to ' + adm, summary: adm + ' can administer permissions for ' + tgt + '.' };
    }
    case 'agent.delegation_revoked': {
      const adm = agentById(d.admin_id)?.name || d.admin_id;
      const tgt = agentById(d.agent_id)?.name || d.agent_id;
      return { icon: 'shield', cat: 'settings', title: 'Revoked delegated admin from ' + adm, summary: adm + ' no longer administers ' + tgt + '.' };
    }
    case 'wake.scheduled':
      return { icon: 'clock', cat: 'settings', title: 'Scheduled reminder' + (who ? ' for ' + who : ''), summary: clip(d.reason) + (d.due_at ? ' · Due ' + fmtDateTime(d.due_at) : '') };
    case 'wake.claimed':
      return { icon: 'clock', cat: 'settings', title: 'Claimed ' + (d.count || 1) + ' due reminder(s)', summary: 'Leased for 10 minutes.' };
    case 'wake.completed':
      return { icon: 'check', cat: 'settings', title: 'Completed reminder', summary: clip(d.reason || '') };
    default:
      return { icon: 'Activity', cat: 'other', title: humanize(k) + (who ? ' · ' + who : ''), summary: clip(typeof d === 'object' ? JSON.stringify(d) : String(d)) };
  }
}

function modeLabel(sendMode, autonomyMode = null) {
  if (sendMode === 'deny') return 'Blocked';
  const resolved = autonomyMode ? normalizeAutonomyMode(autonomyMode, sendMode) : null;
  if (resolved === 'review' || (!resolved && sendMode === 'review')) return 'Review';
  if (resolved === 'campaign') return isRestrictedLiveMode() ? 'Campaign (restricted)' : 'Campaign';
  if (resolved === 'autonomous') return isRestrictedLiveMode() ? 'Autonomous (restricted)' : 'Autonomous';
  if (sendMode === 'allow') {
    return isProspectOutreachEnabled()
      ? 'Campaign / Autonomous'
      : (isRestrictedLiveMode() ? 'Autonomous (restricted)' : 'Campaign');
  }
  return humanize(sendMode);
}

// ---------- Navigation & Rendering Shell ----------

function snapshotViewState() {
  return {
    page, historyView, openKey, selectedPersonId, viewingPerson, peopleFilter,
    campaignTab, selectedCampaignId, viewingCampaign,
    pipelineKind, pipelineStage, selectedRecordId,
    activityQuery, activityActor, activityCategory,
    settingsTab, selectedAgentId, grantFilter,
    scroll: scroller()?.scrollTop || 0,
    goBack
  };
}

function moveTo(nextPage, pushBack = false) {
  if (pushBack) {
    goBack = snapshotViewState();
  } else {
    goBack = null;
  }
  page = nextPage;
  if (nextPage === 'Inbox' && !pushBack) {
    historyView = false;
    openKey = null;
  }
  if (nextPage === 'Pipeline' && !pushBack) {
    selectedRecordId = null;
  }
  if (nextPage === 'People' && !pushBack) {
    viewingPerson = false;
  }
  if (nextPage === 'Campaigns' && !pushBack) {
    viewingCampaign = false;
  }
}

function arrive(scrollY = 0) {
  render();
  $('main').focus({ preventScroll: true });
  scroller()?.scrollTo(0, scrollY);
}

function show(focusDo) {
  render();
  if (focusDo) document.querySelector('[data-do="' + CSS.escape(focusDo) + '"]')?.focus({ preventScroll: true });
}

function renderNavButton(p) {
  const count = p === 'Inbox' ? todoCount() : 0;
  return '<button type="button" class="navbtn ' + (page === p ? 'active' : '') + '" data-do="nav:' + p + '" ' + (page === p ? 'aria-current="page"' : '') + '>' +
    I(p) + '<span>' + p + '</span>' + (count ? '<span class="num">' + count + '</span>' : '') + '</button>';
}

function render() {
  if (!S) return;
  $('nav').innerHTML =
    SCREENS.slice(0, 4).map(renderNavButton).join('') +
    '<div class="navtitle">Oversight</div>' +
    SCREENS.slice(4).map(renderNavButton).join('');

  const moreActive = page === 'Activity' || page === 'Settings';
  $('phone').innerHTML =
    ['Inbox', 'People', 'Campaigns', 'Pipeline'].map(renderNavButton).join('') +
    act('more', '<span>More</span>', 'navbtn ' + (moreActive ? 'active' : ''), 'more', moreActive ? 'aria-current="page"' : '');

  const backLabel = goBack ? ('Back to ' + (goBack.page === 'Pipeline' && goBack.selectedRecordId ? 'Record' : goBack.page)) : '';
  const topLeft = goBack
    ? act('back', esc(backLabel), '', 'back')
    : '<div class="tools">' + I('clock') + '<span>' + esc(fmtToday()) + '</span></div>';

  const sim = S.simulation || {};
  const prospectsLive = isProspectOutreachEnabled();
  const liveMode = isLiveTestMode();
  const restrictedMode = isRestrictedLiveMode();
  const simLive = Boolean(sim.external_delivery);
  const simLabel = prospectsLive
    ? 'Live outreach'
    : (liveMode
        ? (restrictedMode
            ? (simLive ? 'Live test (restricted)' : 'Restricted live test')
            : 'Live test mode')
        : 'Simulation');
  const simCls = 'sim' + ((prospectsLive || simLive) ? ' live' : (liveMode ? ' restricted' : ''));
  const topRight = '<div class="top-right">' +
    act('intelligence','Intelligence','btn sm intelligence-launch') +
    act('refreshNow', '', 'iconbtn', 'refresh', 'aria-label="Refresh workspace" title="Refresh workspace"') +
    act('workspace', esc(simLabel), simCls, liveMode ? 'shield' : 'flask') +
    '</div>';

  const views = {
    Inbox: inboxView,
    People: peopleView,
    Campaigns: campaignsView,
    Pipeline: pipelineView,
    Activity: activityView,
    Settings: settingsView
  };

  $('main').innerHTML = '<div class="frame"><div class="top">' + topLeft + topRight + '</div>' + views[page]() + '</div>';
  document.title = page + ' · ' + (S.workspace || 'Harksome');
  if (S.tenant) {
    window.cometTenants?.mount(S.tenant,tenantCall,selectWorkspace);
    if (!S.tenant.active || S.tenant.role === 'viewer') {
      const note = document.createElement('div');
      note.className = 'notice';
      note.textContent = S.tenant.active ? 'You have view-only access.' : 'Read only. The organization owner can review the subscription under Billing.';
      $('main').querySelector('.top').after(note);
    }
  }
}

// ---------- Screen 1: Inbox ----------

function renderOutreachPausedStrip() {
  const out = outreachState();
  if (!out) return '';
  const prospectsOff = !out.prospects_enabled;
  const autonomyOff = !out.autonomy_enabled;
  if (!prospectsOff && !autonomyOff) return '';
  const hasTestRoute = isLiveTestMode() || (S.simulation?.live_senders ?? 0) > 0 || S.senders.some(s => s.availability === 'live');
  const title = prospectsOff ? 'Prospect outreach paused' : 'Autonomous outreach paused';
  const summary = [
    prospectsOff ? 'Prospects off' : 'Prospects on',
    autonomyOff ? 'Autonomy off' : 'Autonomy on',
    hasTestRoute ? 'Owner test route remains available' : ''
  ].filter(Boolean).join(' · ');
  return '<div class="outreach-strip paused" role="status">' +
    '<div class="outreach-strip-copy">' +
      '<span class="outreach-dot" aria-hidden="true">' + I('pause') + '</span>' +
      '<div><strong>' + esc(title) + '</strong><small>' + esc(summary) + '</small></div>' +
    '</div>' +
    act('goOutreachSettings', 'Outreach authority' + I('right'), 'link') +
  '</div>';
}

function inboxView() {
  const all = inboxItems();
  const pending = all.filter(x => x.needsReview);
  const past = all.filter(x => !x.needsReview);
  const visible = historyView ? past : pending;

  if (openKey === null) {
    if (!historyView && visible.length) openKey = visible[0].key;
  } else if (openKey && !visible.some(x => x.key === openKey)) {
    openKey = (!historyView && visible.length) ? visible[0].key : null;
  }

  const tabs = chooser(
    ['Needs review' + (pending.length ? ' · ' + pending.length : ''), 'History' + (past.length ? ' · ' + past.length : '')],
    historyView ? 1 : 0,
    'scope'
  );

  let body = '';
  if (visible.length) {
    body = visible.map(renderInboxCard).join('');
  } else if (!historyView) {
    body = '<section class="card blank">' +
      '<div class="avatar v2">' + I('check') + '</div>' +
      '<h2>You’re all caught up.</h2>' +
      '<p>' + (past.length
        ? 'No decisions are waiting for you right now.'
        : 'No drafts, newsletter editions or outreach plans are awaiting review. Connected agents submit drafts over MCP.') + '</p>' +
      (past.length
        ? act('scope:1', 'Review history', 'btn')
        : act('nav:Settings', 'Inspect connected agents', 'btn')) +
      '</section>';
  } else {
    body = '<section class="card blank">' +
      '<div class="avatar v2">' + I('Inbox') + '</div>' +
      '<h2>No decision history yet.</h2>' +
      '<p>Approved, declined, revised and cancelled items will appear here with full context.</p>' +
      '</section>';
  }

  const recent = !historyView
    ? sectionHead('Recent activity', navLink('nav:Activity', 'View all')) + renderEventRows(S.events.slice(0, 3))
    : '';

  return '<div class="head"><h1>Inbox</h1>' + tabs + '</div>' + renderOutreachPausedStrip() + body + recent;
}

function renderPromptContext(contactId, fallbackContact = null) {
  const c = fallbackContact || contactById(contactId);
  const pr = promptFor(contactId);
  let block = '';
  let meta = '';
  if (pr?.latest_reply?.body) {
    block = '<blockquote>“' + esc(pr.latest_reply.body) + '”</blockquote>';
    meta = esc((c?.name || 'Customer') + '’s reply · ' + fmtShortTime(pr.latest_reply.created_at) + (pr.latest_reply.source ? ' · ' + pr.latest_reply.source : ''));
  } else if (pr?.latest_memory?.text) {
    block = '<blockquote>' + esc(pr.latest_memory.text) + '</blockquote>';
    meta = esc(humanize(pr.latest_memory.category || 'Observation') + (pr.latest_memory.source ? ' · ' + pr.latest_memory.source : '') + ' · ' + fmtShortTime(pr.latest_memory.created_at));
  } else if (c?.notes) {
    block = '<blockquote>' + esc(c.notes) + '</blockquote>';
    meta = 'Contact notes';
  } else {
    block = '<p class="muted">No prior customer message or observation recorded yet.</p>';
  }
  return '<div><h3>What prompted this</h3>' + block + (meta ? '<small>' + meta + '</small>' : '') +
    (contactId ? navLink('goContact:' + contactId, 'View contact') : '') + '</div>';
}

function renderGoalContext(actorId, agentName) {
  const g = goalForAgent(actorId);
  return '<div class="sep"><h3 class="line">' + I('Goals') + 'Goal</h3>' +
    (g
      ? navLink('openGoal:' + g.id, g.title) + '<small>' + esc(humanize(g.status)) + '</small>'
      : '<p class="muted">No goal assigned to ' + esc(agentName || 'this client') + '.</p>' +
        act('newGoal:' + (actorId || ''), 'Assign goal' + I('right'), 'link')) +
    '</div>';
}

function renderInboxCard(item) {
  const wide = item.key === openKey;
  const raw = item.raw;
  const avHtml = item.type === 'edition' || item.type === 'outreach_edition'
    ? '<span class="avatar v2">' + I('news') + '</span>'
    : item.type === 'issue'
      ? '<span class="avatar ' + (raw.state === 'not_sent' ? 'v1' : 'v4') + '">' + I('alert') + '</span>'
      : avatar(item.title, raw.contact_id || raw.id || item.title);

  const bar = '<button type="button" class="entry" data-do="toggleCard:' + esc(item.key) + '" aria-expanded="' + wide + '">' +
    avHtml +
    '<span class="grow"><strong>' + esc(item.title) + '</strong><small>' + esc(wide ? item.openSubtitle : item.subtitle) + '</small></span>' +
    (item.statusLabel ? tag(item.statusLabel, item.statusClass) : '') +
    '<span class="tiny">' + esc(fmtShortTime(item.sortTime)) + '</span>' +
    I(wide ? 'up' : 'down') +
    '</button>';

  if (!wide) return '<article class="card">' + bar + '</article>';

  if (item.type === 'outreach_edition') {
    const out = outreachState() || {};
    const st = outreachEditionStatusMeta(raw.status);
    const dateText = fmtEditionDate(raw.scheduled_at);
    const digestShort = raw.content_sha256 ? raw.content_sha256.slice(0, 12) + '…' : 'Missing';

    return '<article class="card open" data-outreach-edition="' + esc(raw.id) + '">' + bar +
      '<div class="pair">' +
        '<div class="paper">' +
          '<div class="mini">' + I('news') + 'Newsletter · ' + esc(humanize(raw.topic)) + '</div>' +
          '<h2>' + esc(raw.subject) + '</h2>' +
          (raw.preheader ? '<p class="edition-preheader">' + esc(raw.preheader) + '</p>' : '') +
          '<div class="subline subline-row">' +
            '<span>' + esc(raw.recipient_count) + ' exact recipient' + (raw.recipient_count === 1 ? '' : 's') + '</span>' +
            '<span aria-hidden="true">·</span><span>' + esc(dateText) + '</span>' +
            chip(st.label, st.cls) +
          '</div>' +
          (raw.heading && raw.heading !== raw.subject ? '<h3 class="edition-heading">' + esc(raw.heading) + '</h3>' : '') +
          '<p class="bodycopy">' + esc(raw.body_text) + '</p>' +
        '</div>' +
        '<div class="context">' +
          '<div><h3>Edition summary</h3>' +
            '<div class="facts compact">' +
              '<div><span class="key">Topic</span><span>' + esc(humanize(raw.topic)) + '</span></div>' +
              '<div><span class="key">Recipients</span><strong>' + esc(raw.recipient_count) + ' exact</strong></div>' +
              '<div><span class="key">Scheduled</span><span>' + esc(dateText) + '</span></div>' +
              '<div><span class="key">Delivery</span>' + chip(st.label, st.cls) + '</div>' +
              '<div><span class="key">Resend</span>' + chip(out.resend_ready ? 'Resend ready' : 'Resend not ready', out.resend_ready ? 'good' : 'hold') + '</div>' +
              '<div><span class="key">Digest</span><span class="mono">' + esc(digestShort) + '</span></div>' +
            '</div>' +
            (raw.content_sha256 ? '<details><summary>Content SHA-256</summary><p class="mono wrap" style="margin:6px 0 0">' + esc(raw.content_sha256) + '</p></details>' : '') +
          '</div>' +
          '<div class="sep"><h3 class="line">' + I('shield') + (item.needsReview ? 'Owner authorization' : 'Status') + '</h3>' +
            (item.needsReview
              ? '<p>Explicit owner confirmation is required before sending this newsletter edition. Authorization binds to this exact content SHA-256 digest.</p>' +
                (!out.resend_ready ? '<div class="notice">Resend is not ready yet.</div>' : '')
              : '<p>Delivery status: <strong>' + esc(st.label) + '</strong>.</p>') +
            navLink('goOutreachSettings', 'Outreach authority') +
          '</div>' +
        '</div>' +
      '</div>' +
      (item.needsReview
        ? '<div class="ft">' +
            '<span class="meta">' + I('shield') +
              (out.resend_ready
                ? 'Explicit confirmation required · ' + esc(raw.recipient_count) + ' exact recipient' + (raw.recipient_count === 1 ? '' : 's') + '.'
                : 'Resend not ready · You can reject now or let the server validate authorization.') +
            '</span>' +
            act('openNewsletterReject:' + raw.id, 'Reject', 'btn', '', raw.content_sha256 ? '' : 'disabled title="Content digest missing"') +
            act('openNewsletterAuthorize:' + raw.id, 'Authorize newsletter', 'btn pri', 'check', raw.content_sha256 ? '' : 'disabled title="Content digest missing"') +
          '</div>'
        : '') +
    '</article>';
  }

  if (item.type === 'outreach_invite') {
    const out = outreachState() || {};
    const st = outreachInvitationStatusMeta(raw.status);
    const draftText = inviteDraftOverrides.has(raw.id) ? inviteDraftOverrides.get(raw.id) : raw.note_draft;
    const isModified = inviteDraftOverrides.has(raw.id) && inviteDraftOverrides.get(raw.id) !== raw.note_draft;
    const profileBox = raw.linkedin_url
      ? '<div class="urlbox">' +
          '<a href="' + esc(raw.linkedin_url) + '" target="_blank" rel="noopener noreferrer">' + esc(raw.linkedin_url) + '</a>' +
          '<a class="btn sm" href="' + esc(raw.linkedin_url) + '" target="_blank" rel="noopener noreferrer">' + I('external') + 'Open profile</a>' +
          act('copyInviteLink:' + raw.id, 'Copy link', 'btn sm', 'copy') +
        '</div>'
      : '<div class="notice">Valid LinkedIn profile link unavailable. Verify the contact’s LinkedIn handle before sending manually.</div>';

    const messageDraftBox = raw.message_draft
      ? '<div class="draftbox">' +
          '<div class="draftbox-head">' +
            '<strong>Message draft</strong>' +
            act('copyInviteMessage:' + raw.id, 'Copy message', 'btn sm', 'copy') +
          '</div>' +
          '<p class="bodycopy">' + esc(raw.message_draft) + '</p>' +
        '</div>'
      : '';

    return '<article class="card open" data-outreach-invite="' + esc(raw.id) + '">' + bar +
      '<div class="pair">' +
        '<div class="paper">' +
          '<div class="mini">' + I('People') + 'LinkedIn invitation · Manual handoff' + (raw.version !== null ? ' · v' + esc(raw.version) : '') + '</div>' +
          '<h2>' + esc(raw.contact_name) + '</h2>' +
          '<div class="subline subline-row">' +
            chip('Manual handoff · Never auto-sent', 'hold') +
            chip(out.linkedin_authorized ? 'LinkedIn authorized' : 'LinkedIn not authorized', out.linkedin_authorized ? 'good' : 'hold') +
            (raw.sender_name ? '<span>Sender: ' + esc(raw.sender_name) + '</span>' : '') +
          '</div>' +
          profileBox +
          '<div class="draftbox">' +
            '<div class="draftbox-head">' +
              '<strong>Invitation note draft</strong>' +
              '<div class="line">' +
                '<span class="meta" data-invite-count="' + esc(raw.id) + '">' + esc(draftText.length) + ' / 300 chars</span>' +
                act('copyInviteDraft:' + raw.id, 'Copy draft', 'btn sm', 'copy', draftText ? '' : 'disabled title="No draft note to copy"') +
              '</div>' +
            '</div>' +
            '<p class="bodycopy" data-invite-preview="' + esc(raw.id) + '">' + esc(draftText || '(No draft note provided — you may edit a manual note below or send without a note on LinkedIn.)') + '</p>' +
            (item.needsReview
              ? '<details' + (isModified ? ' open' : '') + '><summary>Adjust draft text before copying</summary>' +
                  '<textarea class="draft-edit" data-invite-draft="' + esc(raw.id) + '" rows="3" maxlength="300" aria-label="Adjust manual LinkedIn draft note" placeholder="Write or refine your personal connection note (max 300 chars)…">' + esc(draftText) + '</textarea>' +
                  '<div class="line" style="justify-content:space-between;margin-top:8px">' +
                    '<small>Local only for copying to LinkedIn.</small>' +
                    (isModified ? act('resetInviteDraft:' + raw.id, 'Reset to proposed draft', 'link') : '') +
                  '</div>' +
                '</details>'
              : '') +
          '</div>' +
          messageDraftBox +
        '</div>' +
        '<div class="context">' +
          (raw.contact_id
            ? renderPromptContext(raw.contact_id, raw.contact)
            : '<div><h3>Why this handoff</h3>' +
                (raw.reason ? '<blockquote>' + esc(raw.reason) + '</blockquote>' : '<p class="muted">No context note attached.</p>') +
              '</div>') +
          (raw.contact_id && raw.reason
            ? '<div class="sep"><h3>Handoff reason</h3><p>' + esc(raw.reason) + '</p></div>'
            : '') +
          '<div class="sep"><h3 class="line">' + I('shield') + (item.needsReview ? 'Manual handoff rules' : 'Recorded outcome') + '</h3>' +
            (item.needsReview
              ? '<p>Harksome <strong>never sends LinkedIn invitations automatically</strong>. Open LinkedIn, paste your note, send manually, then record sent or cancel here.</p>'
              : '<p>' + chip(st.label, st.cls) + (raw.updated_at ? ' · ' + esc(fmtDateTime(raw.updated_at)) : '') + '</p>') +
          '</div>' +
        '</div>' +
      '</div>' +
      (item.needsReview
        ? '<div class="ft">' +
            '<span class="meta">' + I('lock') + 'Manual only · Harksome never auto-sends LinkedIn invitations.</span>' +
            act('openInviteRecord:' + raw.id + ':cancelled', 'Cancel invitation', 'btn') +
            act('openInviteRecord:' + raw.id + ':sent', 'Mark sent manually', 'btn pri', 'check') +
          '</div>'
        : '') +
    '</article>';
  }

  if (item.type === 'action') {
    const blocker = item.needsReview ? actionEligibilityError(raw) : null;
    let whyHtml = '';
    if (item.needsReview) {
      whyHtml = '<p>' + esc(raw.agent) + ' needs your approval before recording this email.</p>' +
        (blocker ? '<div class="notice danger">' + esc(blocker) + '</div>' : '');
    } else if (raw.revision_feedback) {
      whyHtml = '<p>Changes requested by ' + esc(raw.revision_feedback.actor || 'owner') + ' · ' + esc(fmtDateTime(raw.revision_feedback.created_at)) + '.</p>' +
        '<div class="callout">' + esc(raw.revision_feedback.feedback) + '</div>';
    } else {
      const tail = raw.status === 'delivered'
        ? ' · Live delivery confirmed.'
        : raw.status === 'accepted'
          ? ' · Accepted by live provider (unconfirmed).'
          : raw.status === 'dispatching'
            ? ' · Handed to provider; awaiting confirmation.'
            : raw.status === 'unknown'
              ? ' · Delivery outcome unknown; owner decision required.'
              : raw.status === 'failed'
                ? ' · Delivery failed.'
                : raw.status === 'simulated_accepted'
                  ? ' · Accepted in simulation (unconfirmed).'
                  : raw.status === 'simulated'
                    ? (isLiveTestMode() ? ' · Simulation recorded (no live email sent).' : '. No real email was sent.')
                    : '. No real email was sent.';
      whyHtml = '<p>' + esc(item.statusLabel || humanize(raw.status)) + (raw.decided_at ? ' · ' + esc(fmtDateTime(raw.decided_at)) : '') + tail + '</p>';
    }

    return '<article class="card open">' + bar +
      '<div class="pair">' +
        '<div class="paper">' +
          '<div class="mini">' + I('mail') + esc(humanize(raw.channel || 'email')) + ' drafted by ' + esc(raw.agent) + '</div>' +
          '<h2>' + esc(raw.subject || '(No subject)') + '</h2>' +
          '<div class="subline">To ' + esc(item.title) + ' · ' + esc(raw.recipient) + '</div>' +
          '<p class="bodycopy">' + esc(raw.body) + '</p>' +
        '</div>' +
        '<div class="context">' +
          renderPromptContext(raw.contact_id, raw.contact) +
          renderGoalContext(raw.actor_id, raw.agent) +
          '<div class="sep"><h3 class="line">' + I('shield') + (item.needsReview ? 'Why you’re reviewing' : 'Decision') + '</h3>' + whyHtml + '</div>' +
        '</div>' +
      '</div>' +
      (item.needsReview
        ? '<div class="ft">' +
            '<span class="meta">' + I('flask') + 'Simulation only. No email will be sent.' +
            '</span>' +
            act('declineAction:' + raw.id, 'Decline', 'btn') +
            act('reviseAction:' + raw.id, 'Ask for changes', 'btn') +
            act('approveAction:' + raw.id, 'Approve', 'btn pri', 'check', blocker ? 'disabled title="' + esc(blocker) + '"' : '') +
          '</div>'
        : '') +
      '</article>';
  }

  if (item.type === 'edition') {
    const pendingCount = raw.counts?.pending || 0;
    const total = raw.counts?.total || raw.recipients.length;
    const simulated = raw.counts?.simulated || 0;
    const delivered = raw.counts?.delivered || 0;
    const accepted = raw.counts?.accepted || 0;
    const cancelled = raw.counts?.cancelled || 0;
    const rejected = raw.counts?.rejected || 0;
    let whyHtml = '';
    if (item.needsReview) {
      whyHtml = '<p>' + esc(raw.agent) + ' needs your approval before recording this newsletter for ' + pendingCount + ' opted-in subscriber' + (pendingCount === 1 ? '' : 's') + '.</p>';
    } else if (raw.revision_feedback) {
      whyHtml = '<p>Changes requested by ' + esc(raw.revision_feedback.actor || 'owner') + ' · ' + esc(fmtDateTime(raw.revision_feedback.created_at)) + '.</p>' +
        '<div class="callout">' + esc(raw.revision_feedback.feedback) + '</div>';
    } else if (delivered > 0 || accepted > 0) {
      whyHtml = '<p>' + esc(delivered) + ' live delivered, ' + esc(accepted) + ' live accepted, ' + esc(simulated) + ' simulated, ' + esc(rejected) + ' declined, ' + esc(cancelled) + ' cancelled.</p>';
    } else if (isLiveTestMode()) {
      whyHtml = '<p>' + esc(simulated) + ' simulated, ' + esc(rejected) + ' declined, ' + esc(cancelled) + ' cancelled (simulation recorded; no live email sent).</p>';
    } else {
      whyHtml = '<p>' + esc(simulated) + ' approved, ' + esc(rejected) + ' declined, ' + esc(cancelled) + ' cancelled. No real email was sent.</p>';
    }
    const edMetaParts = [pendingCount + ' pending'];
    if (delivered) edMetaParts.push(delivered + ' live delivered');
    if (accepted) edMetaParts.push(accepted + ' live accepted');
    edMetaParts.push(simulated + ' simulated');
    edMetaParts.push(cancelled + ' cancelled');

    return '<article class="card open">' + bar +
      '<div class="pair">' +
        '<div class="paper">' +
          '<div class="mini">' + I('news') + 'Newsletter drafted by ' + esc(raw.agent) + ' · ' + esc(humanize(raw.topic)) + '</div>' +
          '<h2>' + esc(raw.subject) + '</h2>' +
          '<p class="bodycopy">' + esc(raw.body) + '</p>' +
        '</div>' +
        '<div class="context">' +
          '<div><h3>Audience</h3>' +
            '<blockquote>' + esc(total) + ' subscriber' + (total === 1 ? '' : 's') + ' opted in to ' + esc(humanize(raw.topic)) + '. Suppressed contacts are excluded.</blockquote>' +
            '<small>' + esc(edMetaParts.join(' · ')) + '</small>' +
            navLink('editionAudience:' + raw.id, 'View audience') +
          '</div>' +
          renderGoalContext(raw.actor_id, raw.agent) +
          '<div class="sep"><h3 class="line">' + I('shield') + (item.needsReview ? 'Why you’re reviewing' : 'Decision') + '</h3>' + whyHtml + '</div>' +
        '</div>' +
      '</div>' +
      (item.needsReview
        ? '<div class="ft">' +
            '<span class="meta">' + I('flask') + 'Simulation only. No email will be sent.' +
            '</span>' +
            act('declineEdition:' + raw.id, 'Decline', 'btn') +
            act('reviseEdition:' + raw.id, 'Ask for changes', 'btn') +
            act('approveEdition:' + raw.id, 'Approve ' + pendingCount + ' email' + (pendingCount === 1 ? '' : 's'), 'btn pri', 'check') +
          '</div>'
        : '') +
      '</article>';
  }

  if (item.type === 'issue') {
    const camp = campaignById(raw.campaign_id);
    const plan = planById(raw.plan_id);
    const touch = plan?.touches?.find(t => t.id === raw.id);
    const touchSender = touch ? senderById(touch.sender_id) : null;
    const errMsg = raw.delivery_id ? issueErrors.get(raw.delivery_id) : null;
    const canAct = Boolean(raw.delivery_id && !raw.checking && raw.state !== 'not_sent');
    const buttons = canAct
      ? (raw.state === 'unknown'
          ? act('deliveryCheck:' + raw.delivery_id, 'Check again', 'btn', 'refresh') +
            act('openDeliveryResolve:' + raw.delivery_id + ':delivered', 'It arrived', 'btn', 'check')
          : '') +
        act('openDeliveryResolve:' + raw.delivery_id + ':not_delivered', 'Skip', 'btn') +
        act('openDeliveryResolve:' + raw.delivery_id + ':retry', 'Retry', 'btn pri', 'refresh')
      : (raw.reason === 'daily limit' && touchSender
          ? act('editSender:' + touchSender.id, 'Adjust daily limit', 'btn pri', 'edit')
          : (raw.reason === 'daily limit' || raw.reason === 'sender disabled')
            ? act('goAccounts', 'Open sender settings', 'btn pri', 'Settings')
            : raw.plan_id && (raw.reason === 'approval pending' || raw.reason === 'approval invalidated')
              ? act('openInboxItem:plan:' + raw.plan_id, 'Review plan', 'btn pri', 'Inbox')
              : '');
    return '<article class="card open">' + bar +
      '<div class="pair">' +
        '<div class="paper">' +
          '<div class="mini">' + I('alert') + 'Delivery issue · ' + esc(humanize(raw.channel)) + ' · ' + esc(humanize(raw.reason || raw.state)) + '</div>' +
          '<h2>' + esc(raw.subject || humanize(raw.channel) + ' touch') + '</h2>' +
          '<div class="subline">To ' + esc(raw.contact) + ' · ' + esc(raw.recipient) +
            (touchSender ? ' · From ' + esc(touchSender.name) : '') +
            ' · Due ' + esc(fmtDateTime(raw.due_at)) +
            (raw.attempts ? ' · ' + esc(raw.attempts) + ' attempt' + (raw.attempts === 1 ? '' : 's') : '') + '</div>' +
          (touch?.body ? '<p class="bodycopy">' + esc(touch.body) + '</p>' : '<p class="muted">Message did not complete delivery. Review recovery details before authorizing an outcome.</p>') +
          (raw.later_touches ? '<div class="notice"><strong>Later touches paused:</strong> ' + esc(raw.later_touches) + ' later message' + (raw.later_touches === 1 ? '' : 's') + ' to ' + esc(raw.contact) + ' will wait until this touch is resolved.</div>' : '') +
          (errMsg ? '<div class="notice danger notice-row"><span><strong>Action refused:</strong> ' + esc(errMsg) + '</span>' + act('dismissIssueErr:' + raw.delivery_id, 'Dismiss', 'link') + '</div>' : '') +
        '</div>' +
        '<div class="context">' +
          '<div><h3>Recovery guidance</h3>' +
            '<p>' + esc(raw.checking ? 'Asking the provider now.' : (raw.recovery?.owner || 'Review this delivery issue.')) + '</p>' +
            (raw.recovery?.agent ? '<small>Agent guidance: ' + esc(raw.recovery.agent) + '</small>' : '') +
            '<small>Since ' + esc(fmtDateTime(raw.since)) + '</small>' +
            (raw.contact_id ? navLink('goContact:' + raw.contact_id, 'View contact') : '') +
            (camp ? navLink('goCampaign:' + camp.id, 'View campaign: ' + camp.name) : '') +
            (touchSender && (raw.reason === 'daily limit' || raw.reason === 'sender disabled') ? navLink('goAccounts', 'Inspect sender: ' + touchSender.name) : '') +
          '</div>' +
          '<div class="sep"><h3 class="line">' + I('shield') + 'Owner authorization</h3>' +
            '<p>' + (raw.state === 'not_sent'
              ? 'This touch was held before dispatch. Fix the underlying condition or approve a revised plan.'
              : 'Resolving a failed or unknown delivery requires explicit owner authorization. Connected agents can check status but cannot resend.') + '</p>' +
          '</div>' +
        '</div>' +
      '</div>' +
      '<div class="ft">' +
        '<span class="meta">' + I(isLiveTestMode() ? 'shield' : 'flask') +
          (raw.checking
            ? 'Checking with provider now. No resend occurs.'
            : (isProspectOutreachEnabled()
                ? 'Live outreach enabled · Checking never sends; retry checks the provider first.'
                : (isLiveTestMode()
                    ? 'Restricted live test mode · Checking never sends; retry checks the provider first (approved test recipients only).'
                    : 'Simulation only. Checking never sends; retry checks the provider first.'))) +
        '</span>' +
        buttons +
      '</div>' +
    '</article>';
  }

  // Outreach plan review card
  const camp = campaignById(raw.campaign_id);
  const campName = raw.campaign_name || camp?.name || 'Campaign';
  const campBrief = raw.campaign_brief ?? camp?.brief ?? '';
  const blocker = item.needsReview ? planApprovalBlocker(raw) : null;
  let whyHtml = '';
  if (item.needsReview) {
    if (raw.approval === 'invalidated') {
      const reason = raw.latest_decision?.invalidated_reason || 'the contact, audience, sender or author changed';
      whyHtml = '<p>Prior approval was invalidated because <strong>' + esc(reason) + '</strong>.</p>';
    } else {
      whyHtml = '<p>' + esc(raw.agent) + ' proposed version v' + esc(raw.version) + ' of this outreach plan. Every plan version requires owner approval before delivery.</p>';
    }
    if (blocker) whyHtml += '<div class="notice danger">' + esc(blocker) + '</div>';
  } else if (raw.revision_feedback && Number(raw.revision_feedback.version) === raw.version) {
    whyHtml = '<p>Changes requested for v' + esc(raw.version) + ' by ' + esc(raw.revision_feedback.actor || 'owner') + '.</p>' +
      '<div class="callout">' + esc(raw.revision_feedback.feedback) + '</div>';
  } else {
    whyHtml = '<p>' + esc(item.statusLabel || humanize(raw.approval)) + ' (v' + esc(raw.version) + '). Status: ' + esc(humanize(raw.status)) + '.</p>';
  }

  const hasUnipileTouch = (raw.touches || []).some(t => !t.delivery_id && senderById(t.sender_id)?.provider === 'unipile');
  const touchesHtml = raw.touches.map((t, idx) => {
    const s = senderById(t.sender_id);
    const meta = touchStatusMeta(t);
    const senderBadge = s?.provider === 'unipile'
      ? chip(s.enabled && isLiveTestMode() ? (isProspectOutreachEnabled() ? 'Unipile · Live' : 'Unipile · Live test') : 'Unipile')
      : '';
    return '<div class="touch" data-touch-id="' + esc(t.id) + '" data-delivery-status="' + esc(t.delivery_status || '') + '">' +
      '<div class="touch-head">' +
        '<div class="line">' +
          chip('Touch ' + (idx + 1) + ' · ' + humanize(t.channel)) +
          senderBadge +
          '<span class="meta">Due ' + esc(fmtDateTime(t.due_at)) + '</span>' +
        '</div>' +
        chip(meta.label, meta.cls) +
      '</div>' +
      '<small>From ' + esc(s ? s.name + ' (' + s.address + ')' : t.sender_id) + ' → ' + esc(t.recipient) + '</small>' +
      (t.subject ? '<h3 style="margin-top:8px">' + esc(t.subject) + '</h3>' : '') +
      '<div class="touch-body">' + esc(t.body) + '</div>' +
      renderTouchExtras(t) +
    '</div>';
  }).join('');

  return '<article class="card open">' + bar +
    '<div class="pair">' +
      '<div class="paper">' +
        '<div class="mini">' + I('calendar') + 'Outreach plan v' + esc(raw.version) + ' by ' + esc(raw.agent) + ' · ' + esc(campName) + '</div>' +
        '<h2>' + esc(raw.touches.length) + ' scheduled touch' + (raw.touches.length === 1 ? '' : 'es') + ' for ' + esc(item.title) + '</h2>' +
        '<div class="subline">' + esc(fmtSchedule(raw)) + ' · Stops on ' + esc((raw.stop_on || []).join(', ')) + '</div>' +
        '<div class="touchlist">' + (touchesHtml || '<p class="muted">No touches scheduled.</p>') + '</div>' +
      '</div>' +
      '<div class="context">' +
        renderPromptContext(raw.contact_id, raw.contact) +
        (camp || raw.campaign_name
          ? '<div class="sep"><h3 class="line">' + I('Campaigns') + 'Campaign</h3>' +
            (campBrief ? '<p>' + esc(campBrief) + '</p>' : '') +
            (camp ? navLink('goCampaign:' + camp.id, campName) : '<small>' + esc(campName) + '</small>') + '</div>'
          : '') +
        renderGoalContext(raw.actor_id, raw.agent) +
        '<div class="sep"><h3 class="line">' + I('shield') + (item.needsReview ? 'Why you’re reviewing' : 'Decision') + '</h3>' + whyHtml + '</div>' +
      '</div>' +
    '</div>' +
    (item.needsReview
      ? '<div class="ft">' +
          '<span class="meta">' + I(isLiveTestMode() ? 'shield' : 'flask') +
            (isProspectOutreachEnabled()
              ? (hasUnipileTouch
                  ? 'Live outreach enabled · Authorized LinkedIn/email senders deliver externally within server-validated limits.'
                  : 'Simulation sender selected · Live outreach only delivers externally on enabled live senders.')
              : (isLiveTestMode()
                  ? (hasUnipileTouch
                      ? 'Restricted live test mode · Authorized LinkedIn/email routes deliver only to approved test recipients.'
                      : 'Simulation sender selected · Restricted live test mode only sends live on authorized Unipile routes.')
                  : 'Simulation only. No live outreach will be sent.')) +
          '</span>' +
          act('declinePlan:' + raw.id + ':' + raw.version, 'Decline', 'btn') +
          act('revisePlan:' + raw.id + ':' + raw.version, 'Ask for changes', 'btn') +
          act('approvePlan:' + raw.id + ':' + raw.version, 'Approve plan', 'btn pri', 'check', blocker ? 'disabled title="' + esc(blocker) + '"' : '') +
        '</div>'
      : '') +
    '</article>';
}

// ---------- Screen 2: People ----------

function sortedContacts(q) {
  const needle = (q || '').trim().toLowerCase();
  return [...(S?.contacts || [])]
    .filter(c => {
      if (!needle) return true;
      const hay = [
        c.name, c.company, c.email, c.notes,
        ...(c.topics || []),
        ...Object.values(c.addresses || {})
      ].join(' ').toLowerCase();
      return hay.includes(needle);
    })
    .sort((a, b) => a.name.localeCompare(b.name));
}

function renderPeopleList() {
  const list = sortedContacts(peopleFilter);
  if (!list.length) {
    return '<div class="blank"><p>' + (peopleFilter.trim() ? 'No matching people.' : 'No people in this workspace yet.') + '</p>' +
      (peopleFilter.trim() ? act('clearPeople', 'Clear search', 'btn') : act('newContact', 'Add person', 'btn pri', 'add')) + '</div>';
  }
  return list.map(c =>
    act(
      'selectPerson:' + c.id,
      avatar(c.name, c.id) +
      '<span class="grow"><strong>' + esc(c.name) + '</strong><small>' + esc(c.company || emailLabel(c)) + '</small></span>' +
      (c.suppressed ? '<span title="Do not contact" aria-label="Suppressed">' + I('stop') + '</span>' : ''),
      'person ' + (selectedPersonId === c.id ? 'active' : '')
    )
  ).join('');
}

function peopleView() {
  const header = '<div class="head"><h1>People</h1><div class="head-actions">' +
    act('newContact', 'Add person', 'btn pri', 'add') + '</div></div>';

  if (!S.contacts.length) {
    return header + '<section class="card blank">' +
      '<div class="avatar v2">' + I('People') + '</div>' +
      '<h2>No people yet.</h2>' +
      '<p>Add contacts here or let a connected external client create them over MCP.</p>' +
      act('newContact', 'Add first person', 'btn pri', 'add') +
      '</section>';
  }

  return header +
    '<div class="directory ' + (viewingPerson ? 'viewing' : '') + '">' +
      '<div class="index">' +
        '<div class="finder">' + I('search') + '<input type="search" id="peopleSearch" aria-label="Find a person or company" placeholder="Find a person or company" value="' + esc(peopleFilter) + '"></div>' +
        '<div id="peopleList">' + renderPeopleList() + '</div>' +
      '</div>' +
      '<div class="profile" id="personProfile">' + renderPersonProfile() + '</div>' +
    '</div>';
}

function renderPersonProfile() {
  const c = contactById(selectedPersonId);
  if (!c) return '<div class="empty">Select a person to inspect their relationship, messages, records and consent.</div>';

  const extra = extraContacts.get(c.id);
  const pr = promptFor(c.id);
  const mergedRecords = [...S.records, ...(extra?.records || []).filter(r => !S.records.some(x => x.id === r.id))];
  const companyRec = mergedRecords.find(r => r.kind === 'company' && (
    r.contact_ids?.includes(c.id) || (c.company && r.title.toLowerCase() === c.company.toLowerCase())
  ));
  const relatedRecords = mergedRecords.filter(r => r.contact_ids?.includes(c.id));
  const contactActions = S.actions.filter(a => a.contact_id === c.id);
  const contactPlans = S.plans.filter(p => p.contact_id === c.id);
  const contactIssues = deliveryIssues().filter(x => x.contact_id === c.id);
  const contactEvents = [...S.events.filter(e => e.contact_id === c.id), ...(extra?.events || []).filter(e => !S.events.some(x => x.id === e.id))]
    .sort((a, b) => b.id - a.id);
  const addresses = Object.entries(c.addresses || {});
  const subs = c.subscriptions || [];

  let standingText = c.notes || '';
  if (pr?.latest_reply?.body) {
    standingText += (standingText ? '\n\n' : '') + 'Latest reply (' + fmtShortTime(pr.latest_reply.created_at) + '): “' + pr.latest_reply.body + '”';
  } else if (pr?.latest_memory?.text) {
    standingText += (standingText ? '\n\n' : '') + 'Latest note (' + (pr.latest_memory.source || 'agent') + '): ' + pr.latest_memory.text;
  }

  const consentHtml = subs.length
    ? '<div style="display:flex;flex-direction:column;gap:8px;flex:1">' + subs.map(s =>
        '<div class="line" style="flex-wrap:wrap">' +
          chip(humanize(s.topic) + ' · ' + (s.subscribed ? 'Opted in' : 'Unsubscribed'), s.subscribed ? 'good' : 'stop') +
          '<small>' + esc(s.evidence || 'No evidence recorded') + ' · ' + esc(fmtShortTime(s.updated_at)) + '</small>' +
        '</div>'
      ).join('') + '<div>' + act('manageTopics:' + c.id, 'Manage consent' + I('right'), 'link') + '</div></div>'
    : '<div class="line" style="flex-wrap:wrap"><span>None recorded</span>' + act('manageTopics:' + c.id, 'Record opt-in' + I('right'), 'link') + '</div>';

  const channelsHtml = '<div style="display:flex;flex-direction:column;gap:6px;flex:1">' +
    (addresses.length
      ? '<div class="line" style="flex-wrap:wrap">' + addresses.map(([ch, addr]) => chip(humanize(ch) + ': ' + addr)).join('') + '</div>'
      : '<span class="muted">Email only</span>') +
    '<div>' + act('setAddress:' + c.id, 'Set LinkedIn / WhatsApp / SMS' + I('right'), 'link') + '</div></div>';

  const convHtml = contactActions.length
    ? '<div class="card">' + contactActions.slice(0, 10).map(a => {
        const openIssue = a.touch_id ? issueByTouchId(a.touch_id) : null;
        const key = openIssue ? 'issue:' + openIssue.id : (a.edition_id ? 'edition:' + a.edition_id : (a.plan_id ? 'plan:' + a.plan_id : 'action:' + a.id));
        const st = openIssue
          ? (openIssue.state === 'unknown' ? 'Unknown outcome' : 'Delivery failed')
          : a.status === 'pending'
            ? 'Needs review'
            : a.revision_feedback
              ? 'Changes requested'
              : a.status === 'delivered'
                ? 'Delivered (live)'
                : a.status === 'accepted'
                  ? 'Live accepted (unconfirmed)'
                  : a.status === 'simulated_accepted'
                    ? (isLiveTestMode() ? 'Simulated · Accepted (unconfirmed)' : 'Accepted (unconfirmed)')
                    : a.status === 'unknown'
                      ? 'Unknown outcome'
                      : a.status === 'failed' && a.delivery_resolved_at
                        ? 'Failed (skipped)'
                        : humanize(a.status);
        return act('openInboxItem:' + key,
          I(openIssue ? 'alert' : (a.edition_id ? 'news' : 'mail')) +
          '<span class="grow"><strong>' + esc(a.subject || humanize(a.channel) + ' message') + '</strong>' +
          '<small>' + esc(st) + (a.delivery_reason ? ' · ' + esc(humanize(a.delivery_reason)) : '') + ' · ' + esc(a.agent) + ' · ' + esc(humanize(a.source)) + ' · ' + esc(fmtShortTime(a.created_at)) + '</small></span>' +
          (openIssue ? chip('Resolve', 'stop') : actionStatusChip(a)) +
          I('right'),
          'row'
        );
      }).join('') + '</div>'
    : '<p class="muted">No messages drafted' + (isLiveTestMode() ? ', simulated or sent' : ' or simulated') + ' for ' + esc(c.name) + ' yet.</p>';

  const issuesBanner = contactIssues.length
    ? '<div class="exception-list" style="margin-top:16px">' + contactIssues.map(x =>
        '<div class="exception ' + (x.state === 'not_sent' ? '' : 'stop') + '">' +
          '<div class="line">' + I('alert') + '<span><strong>' + esc(x.state === 'not_sent' ? 'Held' : humanize(x.state)) + ':</strong> ' + esc(humanize(x.reason || x.state)) + (x.subject ? ' · ' + esc(x.subject) : '') + '</span></div>' +
          navLink('openInboxItem:issue:' + x.id, 'Resolve in Inbox') +
        '</div>'
      ).join('') + '</div>'
    : '';

  const plansHtml = contactPlans.length
    ? '<h3>Outreach schedules</h3>' + contactPlans.map(p => {
        const camp = campaignById(p.campaign_id);
        return act('goCampaign:' + p.campaign_id,
          I('Campaigns') +
          '<span class="grow"><strong>' + esc(camp?.name || 'Campaign') + '</strong>' +
          '<small>' + esc(humanize(p.status)) + ' · Approval: ' + esc(humanize(p.approval)) + ' · ' + esc(fmtTouchCounts(p.touches)) + '</small></span>' +
          (p.owner_hold ? chip('Owner hold', 'hold') : '') +
          I('right'),
          'fieldlink'
        );
      }).join('')
    : '';

  const recordsHtml = relatedRecords.length
    ? '<h3>Related records</h3>' + relatedRecords.map(r =>
        act('goRecord:' + r.id,
          I('Pipeline') +
          '<span class="grow"><strong>' + esc(r.title) + '</strong><small>' + esc(humanize(r.kind)) + (r.stage ? ' · ' + esc(r.stage) : '') + '</small></span>' +
          I('right'),
          'fieldlink'
        )
      ).join('')
    : '';

  return act('peopleBack', 'All people', 'link phone', 'back') +
    '<div class="line">' +
      avatar(c.name, c.id, 'big') +
      '<div class="grow"><h2>' + esc(c.name) + '</h2>' +
        (companyRec ? navLink('goRecord:' + companyRec.id, companyRec.title) : '<small>' + esc(c.company || 'No company') + '</small>') +
      '</div>' +
      '<div class="tools">' +
        act('intelligence:' + c.id, 'Research &amp; AI', 'btn sm') +
        act('recordReply:' + c.id, 'Record reply', 'btn sm', 'mail') +
        act('addMemory:' + c.id, 'Add note', 'btn sm', 'note') +
        act('editContact:' + c.id, 'Edit', 'btn sm', 'edit') +
      '</div>' +
    '</div>' +
    '<div class="summary"><h3>Where things stand</h3><p style="white-space:pre-line">' +
      esc(standingText || 'No summary notes yet. Add notes or wait for a connected client to record context.') +
    '</p></div>' +
    '<div class="facts">' +
      '<div><span class="key">Email</span><span class="wrap">' + esc(emailLabel(c)) + '</span></div>' +
      '<div><span class="key">Channels</span>' + channelsHtml + '</div>' +
      '<div><span class="key">Outreach</span>' + (c.suppressed ? tag('Do not contact', 'stop') : (emailMissing(c) ? '<span>Email unavailable</span>' : '<span>No restrictions</span>')) + '</div>' +
      '<div><span class="key">Consent</span>' + consentHtml + '</div>' +
    '</div>' +
    issuesBanner +
    '<h3>Conversations &amp; messages</h3>' + convHtml +
    plansHtml +
    recordsHtml +
    '<h3>Activity</h3>' + renderEventRows(contactEvents.slice(0, 20));
}

// ---------- Screen 3: Campaigns ----------

function campaignExceptions(camp, aud, plans) {
  const out = [];
  const memberIds = aud?.contact_ids || [];
  const plannedIds = new Set(plans.map(p => p.contact_id));

  for (const cid of memberIds) {
    const c = contactById(cid);
    if (c?.suppressed) {
      out.push({ severity: 'stop', text: c.name + ' is in the audience but marked Do not contact (suppressed).', link: 'goContact:' + cid, label: 'View contact' });
    } else if (!plannedIds.has(cid)) {
      out.push({ severity: 'hold', text: (c?.name || ('Contact ' + cid.slice(0, 8) + '…')) + ' is in the audience with no individual schedule yet.', link: c ? ('goContact:' + cid) : null, label: c ? 'View contact' : '' });
    }
  }

  for (const p of plans) {
    const c = p.contact || contactById(p.contact_id);
    const who = c?.name || 'Contact';
    if (p.approval === 'invalidated') {
      const reason = p.latest_decision?.invalidated_reason || 'underlying state changed';
      out.push({ severity: 'stop', text: who + '’s plan approval was invalidated (' + reason + ').', link: 'openInboxItem:plan:' + p.id, label: 'Review in Inbox' });
    } else if (p.approval === 'rejected') {
      const hasRev = p.revision_feedback && Number(p.revision_feedback.version) === p.version;
      out.push({ severity: 'hold', text: who + '’s plan v' + p.version + (hasRev ? ' has changes requested.' : ' was declined.'), link: 'openInboxItem:plan:' + p.id, label: 'Open in Inbox' });
    } else if (p.approval === 'pending' && ['active', 'paused'].includes(p.status)) {
      out.push({ severity: 'hold', text: who + '’s plan v' + p.version + ' is awaiting owner approval.', link: 'openInboxItem:plan:' + p.id, label: 'Review in Inbox' });
    }
    if (p.owner_hold) {
      out.push({ severity: 'hold', text: who + '’s schedule is under an owner pause. Only an owner can resume it.', link: null, label: '' });
    }
    if (p.status === 'stopped') {
      out.push({ severity: 'stop', text: who + '’s schedule stopped automatically on a stop condition.', link: 'goContact:' + p.contact_id, label: 'View contact' });
    }
    if (c && c.version !== p.contact_version && ['active', 'paused'].includes(p.status)) {
      out.push({ severity: 'stop', text: who + ' changed since plan v' + p.version + ' was saved (stale contact version).', link: 'goContact:' + p.contact_id, label: 'View contact' });
    }
  }

  for (const x of deliveryIssues().filter(i => i.campaign_id === camp.id)) {
    const label = x.state === 'not_sent' ? 'held' : (x.state === 'unknown' ? 'has an unknown delivery outcome' : 'failed delivery');
    out.push({
      severity: x.state === 'not_sent' ? 'hold' : 'stop',
      text: (x.contact || x.recipient) + '’s touch ' + label + ' (' + humanize(x.reason || x.state) + ').',
      link: 'openInboxItem:issue:' + x.id,
      label: 'Resolve in Inbox'
    });
  }
  return out;
}

function campaignsView() {
  const tabs = chooser(
    [
      'Outreach · ' + S.campaigns.length,
      'Newsletters · ' + S.editions.length,
      'Audiences · ' + S.audiences.length
    ],
    campaignTab,
    'campTab'
  );
  const cta = campaignTab === 2
    ? act('newAudience', 'New audience', 'btn pri', 'add')
    : act('newCampaign', 'New campaign', 'btn pri', 'add', S.audiences.length ? '' : 'title="Create an audience first"');

  const header = '<div class="head"><h1>Campaigns</h1><div class="head-actions">' + tabs + cta + '</div></div>';
  if (campaignTab === 0) return header + outreachCampaignsTab();
  if (campaignTab === 1) return header + newslettersTab();
  return header + audiencesTab();
}

function outreachCampaignsTab() {
  if (!S.campaigns.length) {
    return '<section class="card blank">' +
      '<div class="avatar v2">' + I('Campaigns') + '</div>' +
      '<h2>No outreach campaigns yet.</h2>' +
      '<p>Create an audience and campaign here, or let a connected external client propose per-contact schedules over MCP.</p>' +
      (S.audiences.length
        ? act('newCampaign', 'New campaign', 'btn pri', 'add')
        : act('newAudience', 'Create first audience', 'btn pri', 'add')) +
      '</section>';
  }

  const listHtml = S.campaigns.map(c => {
    const count = S.plans.filter(p => p.campaign_id === c.id).length;
    const statusCls = c.status === 'active' ? '' : (c.status === 'paused' ? 'hold' : (c.status === 'cancelled' ? 'stop' : 'muted'));
    return act(
      'selectCampaign:' + c.id,
      '<span class="grow"><strong>' + esc(c.name) + '</strong>' +
      '<small>' + esc(humanize(c.status)) + (c.owner_hold ? ' · Owner hold' : '') + ' · ' + esc(count) + ' schedule' + (count === 1 ? '' : 's') + '</small></span>' +
      tag(humanize(c.status), statusCls),
      'person ' + (selectedCampaignId === c.id ? 'active' : '')
    );
  }).join('');

  return '<div class="directory ' + (viewingCampaign ? 'viewing' : '') + '">' +
    '<div class="index">' + listHtml + '</div>' +
    '<div class="profile">' + renderCampaignDetail() + '</div>' +
    '</div>';
}

function renderCampaignDetail() {
  const camp = campaignById(selectedCampaignId);
  if (!camp) return '<div class="empty">Select a campaign to inspect its audience, individual schedules, exceptions and pause controls.</div>';

  const aud = audienceById(camp.audience_id);
  const plans = S.plans.filter(p => p.campaign_id === camp.id);
  const exceptions = campaignExceptions(camp, aud, plans);
  const finalState = camp.status === 'completed' || camp.status === 'cancelled';
  const statusCls = camp.status === 'active' ? '' : (camp.status === 'paused' ? 'hold' : (camp.status === 'cancelled' ? 'stop' : 'muted'));

  const controls = [];
  if (!finalState) {
    if (camp.status === 'paused') {
      controls.push(act('campaignStatus:' + camp.id + ':active', 'Resume', 'btn sm pri', 'play'));
    } else {
      controls.push(act('campaignStatus:' + camp.id + ':paused', 'Pause campaign', 'btn sm', 'pause'));
    }
    if (camp.status === 'draft') {
      controls.push(act('campaignStatus:' + camp.id + ':active', 'Activate', 'btn sm pri', 'play'));
    }
    controls.push(act('editCampaign:' + camp.id, 'Edit', 'btn sm', 'edit'));
    controls.push(act('cancelCampaign:' + camp.id, 'Cancel', 'btn sm red', 'x'));
  }
  controls.push(act('viewHistory:campaign:' + camp.id, 'History', 'btn sm', 'history'));

  const holdBanner = camp.owner_hold
    ? '<div class="notice"><strong>Owner pause active.</strong> Connected agents cannot resume this campaign until an owner resumes it.</div>'
    : '';

  const exHtml = exceptions.length
    ? '<div class="exception-list">' + exceptions.map(ex =>
        '<div class="exception ' + (ex.severity === 'stop' ? 'stop' : '') + '">' +
          '<div class="line">' + I('alert') + '<span>' + esc(ex.text) + '</span></div>' +
          (ex.link ? navLink(ex.link, ex.label) : '') +
        '</div>'
      ).join('') + '</div>'
    : '<p class="muted">No exceptions — audience members and schedules are clear.</p>';

  const membersHtml = aud && aud.contact_ids.length
    ? aud.contact_ids.map(cid => {
        const c = contactById(cid);
        if (!c) {
          return act('goContact:' + cid,
            '<span class="eventicon">' + I('People') + '</span>' +
            '<span class="grow"><strong>Contact outside loaded 500</strong><small class="mono">' + esc(cid) + '</small></span>' +
            chip('Preserved', 'muted') +
            I('right'),
            'fieldlink'
          );
        }
        const chans = ['email', ...Object.keys(c.addresses || {})].map(humanize).join(', ');
        return act('goContact:' + c.id,
          avatar(c.name, c.id, 'small') +
          '<span class="grow"><strong>' + esc(c.name) + '</strong><small>' + esc(c.company ? c.company + ' · ' : '') + esc(chans) + '</small></span>' +
          (c.suppressed ? chip('Suppressed', 'stop') : '') +
          I('right'),
          'fieldlink'
        );
      }).join('')
    : '<p class="muted">No active contacts in this audience yet.</p>';

  const plansHtml = plans.length
    ? plans.map(p => {
        const c = p.contact || contactById(p.contact_id);
        const nextTouch = p.touches.find(t => !t.delivery_id);
        const canControl = ['active', 'paused'].includes(p.status) && !finalState;
        const approvalCls = p.approval === 'approved' ? 'good' : (p.approval === 'rejected' ? 'stop' : 'hold');
        const stCls = p.status === 'active' ? '' : (p.status === 'paused' || p.status === 'stopped' ? 'hold' : 'muted');

        const touchRows = p.touches.map((t, idx) => {
          const s = senderById(t.sender_id);
          const meta = touchStatusMeta(t);
          const senderBadge = s?.provider === 'unipile'
            ? chip(s.enabled && isLiveTestMode() ? (isProspectOutreachEnabled() ? 'Unipile · Live' : 'Unipile · Live test') : 'Unipile')
            : '';
          return '<div class="touch" data-touch-id="' + esc(t.id) + '" data-delivery-status="' + esc(t.delivery_status || '') + '">' +
            '<div class="touch-head">' +
              '<div class="line">' + chip('#' + (idx + 1) + ' · ' + humanize(t.channel)) + senderBadge + '<span class="meta">' + esc(fmtDateTime(t.due_at)) + '</span></div>' +
              '<div class="line">' + chip(meta.label, meta.cls) + '</div>' +
            '</div>' +
            '<small>Sender: ' + esc(s ? s.name + ' (' + s.address + ')' : t.sender_id) + ' → ' + esc(t.recipient) + '</small>' +
            (t.subject ? '<strong style="display:block;margin-top:6px">' + esc(t.subject) + '</strong>' : '') +
            '<div class="touch-body">' + esc(t.body) + '</div>' +
            renderTouchExtras(t) +
          '</div>';
        }).join('');

        return '<article class="card plan-card" data-plan-id="' + esc(p.id) + '">' +
          '<div class="plan-top">' +
            '<div class="line">' +
              avatar(c?.name || '?', p.contact_id, 'small') +
              '<div><strong>' + (c ? act('goContact:' + c.id, esc(c.name), 'link') : 'Unknown contact') + '</strong>' +
              '<small>By ' + esc(p.agent) + ' · v' + esc(p.version) + ' · ' + esc(fmtTouchCounts(p.touches)) + '</small></div>' +
            '</div>' +
            '<div class="line" style="flex-wrap:wrap">' +
              tag(humanize(p.status), stCls) +
              chip('Approval: ' + humanize(p.approval), approvalCls) +
              (p.owner_hold ? chip('Owner hold', 'hold') : '') +
            '</div>' +
          '</div>' +
          '<div class="plan-meta">' +
            '<span>' + esc(fmtSchedule(p)) + '</span>' +
            '<span>Stops: ' + esc((p.stop_on || []).join(', ')) + '</span>' +
            (nextTouch ? '<span>Next due: ' + esc(fmtDateTime(nextTouch.due_at)) + '</span>' : '') +
          '</div>' +
          (p.latest_decision?.invalidated_reason ? '<div class="notice danger">Approval invalidated: ' + esc(p.latest_decision.invalidated_reason) + '</div>' : '') +
          '<details><summary>Inspect ' + esc(p.touches.length) + ' touch' + (p.touches.length === 1 ? '' : 'es') + '</summary><div class="touchlist">' + (touchRows || '<p class="muted">No touches.</p>') + '</div></details>' +
          '<div class="plan-actions">' +
            (canControl && p.status === 'active' ? act('planStatus:' + p.id + ':' + p.version + ':paused', 'Pause plan', 'btn sm', 'pause') : '') +
            (canControl && p.status === 'paused' ? act('planStatus:' + p.id + ':' + p.version + ':active', 'Resume plan', 'btn sm pri', 'play') : '') +
            (canControl ? act('cancelPlan:' + p.id + ':' + p.version, 'Cancel plan', 'btn sm red', 'x') : '') +
            ((p.approval === 'pending' || p.approval === 'invalidated') && canControl ? act('openInboxItem:plan:' + p.id, 'Review in Inbox', 'btn sm pri', 'Inbox') : '') +
            act('viewHistory:plan:' + p.id, 'History', 'btn sm', 'history') +
          '</div>' +
        '</article>';
      }).join('')
    : '<div class="card blank"><p>No individual contact schedules exist in this campaign yet. Connected agents propose per-contact plans over MCP.</p></div>';

  return act('campBack', 'All campaigns', 'link phone', 'back') +
    '<div class="line" style="justify-content:space-between;flex-wrap:wrap">' +
      '<div><div class="line" style="flex-wrap:wrap"><h2>' + esc(camp.name) + '</h2>' + tag(humanize(camp.status), statusCls) + (camp.owner_hold ? chip('Owner hold', 'hold') : '') + '</div>' +
      '<small>Version ' + esc(camp.version) + ' · Updated ' + esc(fmtDateTime(camp.updated_at)) + '</small></div>' +
      '<div class="tools">' + controls.join('') + '</div>' +
    '</div>' +
    holdBanner +
    '<div class="summary"><h3>Campaign brief</h3><p style="white-space:pre-line">' + esc(camp.brief || 'No brief recorded yet.') + '</p></div>' +
    '<h3>Exceptions (' + exceptions.length + ')</h3>' + exHtml +
    '<div class="section"><h2>Audience · ' + esc(aud?.name || 'Audience') + ' (' + esc(aud?.contact_ids?.length || 0) + ')</h2>' +
      (aud ? act('editAudience:' + aud.id, 'Edit audience', 'link', 'edit') : '') + '</div>' +
    '<div class="card">' + membersHtml + '</div>' +
    '<h3>Individual schedules (' + plans.length + ')</h3>' + plansHtml;
}

function newslettersTab() {
  // Aggregate topics across contacts
  const topicMap = new Map();
  for (const c of S.contacts) {
    for (const s of (c.subscriptions || [])) {
      if (!topicMap.has(s.topic)) topicMap.set(s.topic, { topic: s.topic, eligible: 0, suppressed: 0, unsubscribed: 0 });
      const row = topicMap.get(s.topic);
      if (s.subscribed) {
        if (c.suppressed) row.suppressed++;
        else row.eligible++;
      } else {
        row.unsubscribed++;
      }
    }
  }
  const topics = [...topicMap.values()].sort((a, b) => a.topic.localeCompare(b.topic));

  const editionsHtml = S.editions.length
    ? S.editions.map(e => {
        const c = e.counts || {};
        const recRows = (e.recipients || []).map(r => {
          const person = contactById(r.contact_id);
          const displayName = person?.name || r.contact_name || r.recipient;
          const statusChip = r.status === 'delivered'
            ? chip('Delivered (live)', 'good')
            : r.status === 'accepted'
              ? chip('Live accepted (unconfirmed)', 'hold')
              : r.status === 'simulated'
                ? chip('Simulated', 'good')
                : r.status === 'simulated_accepted'
                  ? chip(isLiveTestMode() ? 'Simulated · Accepted (unconfirmed)' : 'Accepted (unconfirmed)', 'hold')
                  : chip(humanize(r.status), r.status === 'pending' ? 'hold' : 'stop');
          return act('goContact:' + r.contact_id,
            avatar(displayName, r.contact_id, 'small') +
            '<span class="grow"><strong>' + esc(displayName) + '</strong><small>' + esc(r.recipient) + '</small></span>' +
            statusChip +
            I('right'),
            'fieldlink'
          );
        }).join('');
        return '<article class="card plan-card">' +
          '<div class="plan-top">' +
            '<div><div class="line" style="flex-wrap:wrap">' + chip(humanize(e.topic), 'good') + '<small>' + esc(e.agent) + ' · ' + esc(fmtDateTime(e.created_at)) + '</small></div>' +
            '<h3 style="margin-top:8px">' + esc(e.subject) + '</h3></div>' +
            '<div class="tools">' +
              (c.pending > 0 ? act('openInboxItem:edition:' + e.id, 'Review in Inbox', 'btn sm pri', 'Inbox') : '') +
            '</div>' +
          '</div>' +
          '<div class="plan-meta">' +
            '<span>' + esc(c.total || 0) + ' total</span>' +
            '<span>' + esc(c.pending || 0) + ' pending</span>' +
            (c.delivered ? '<span>' + esc(c.delivered) + ' live delivered</span>' : '') +
            (c.accepted ? '<span>' + esc(c.accepted) + ' live accepted</span>' : '') +
            '<span>' + esc(c.simulated || 0) + ' simulated</span>' +
            '<span>' + esc(c.rejected || 0) + ' declined</span>' +
            '<span>' + esc(c.cancelled || 0) + ' cancelled</span>' +
          '</div>' +
          (e.revision_feedback ? '<div class="callout">Changes requested: ' + esc(e.revision_feedback.feedback) + '</div>' : '') +
          '<details><summary>Inspect body and ' + esc(e.recipients.length) + ' recipient(s)</summary>' +
            '<p class="bodycopy" style="margin:12px 0">' + esc(e.body) + '</p>' + recRows +
          '</details>' +
        '</article>';
      }).join('')
    : '<section class="card blank"><div class="avatar v2">' + I('news') + '</div><h2>No newsletter editions yet.</h2><p>Record topic opt-ins on People profiles, enable Newsletters for an external client in Settings, and editions requested over MCP will appear here.</p></section>';

  const topicsHtml = sectionHead('Newsletter topics & consent') +
    (topics.length
      ? '<div class="card">' + topics.map(t =>
          '<div class="row">' +
            '<span class="eventicon">' + I('news') + '</span>' +
            '<span class="grow"><strong>' + esc(humanize(t.topic)) + '</strong>' +
            '<small>' + esc(t.eligible) + ' eligible · ' + esc(t.suppressed) + ' suppressed · ' + esc(t.unsubscribed) + ' unsubscribed</small></span>' +
            chip(t.eligible + ' eligible', t.eligible ? 'good' : '') +
          '</div>'
        ).join('') + '</div>'
      : '<p class="muted">No topic subscriptions recorded yet. Record consent with evidence on any person in People.</p>');

  return editionsHtml + topicsHtml;
}

function audiencesTab() {
  if (!S.audiences.length) {
    return '<section class="card blank"><div class="avatar v2">' + I('People') + '</div><h2>No audiences yet.</h2><p>Group contacts into an audience to anchor one or more outreach campaigns.</p>' +
      act('newAudience', 'New audience', 'btn pri', 'add') + '</section>';
  }
  return S.audiences.map(u => {
    const camps = S.campaigns.filter(c => c.audience_id === u.id);
    const loadedMembers = u.contact_ids.map(cid => contactById(cid)).filter(Boolean);
    const unloadedCount = u.contact_ids.length - loadedMembers.length;
    return '<article class="card plan-card">' +
      '<div class="plan-top">' +
        '<div><h3>' + esc(u.name) + '</h3>' +
        '<small>' + esc(u.contact_ids.length) + ' active contact' + (u.contact_ids.length === 1 ? '' : 's') + ' · Version ' + esc(u.version) + ' · Updated ' + esc(fmtDateTime(u.updated_at)) + '</small></div>' +
        '<div class="tools">' +
          act('editAudience:' + u.id, 'Edit', 'btn sm', 'edit') +
          act('viewHistory:audience:' + u.id, 'History', 'btn sm', 'history') +
        '</div>' +
      '</div>' +
      (camps.length ? '<div class="plan-meta"><span>Used by: ' + esc(camps.map(c => c.name).join(', ')) + '</span></div>' : '') +
      (u.contact_ids.length
        ? '<div class="pills" style="margin:12px 0 0">' + loadedMembers.slice(0, 12).map(c =>
            act('goContact:' + c.id, esc(c.name) + (c.suppressed ? ' (suppressed)' : ''), 'pillbtn')
          ).join('') +
          (loadedMembers.length > 12 ? '<span class="meta">+' + (loadedMembers.length - 12) + ' more</span>' : '') +
          (unloadedCount > 0 ? chip(unloadedCount + ' outside loaded 500') : '') + '</div>'
        : '<p class="muted" style="margin-top:10px">No contacts assigned yet.</p>') +
    '</article>';
  }).join('');
}

// ---------- Screen 4: Pipeline ----------

function pipelineView() {
  if (selectedRecordId) {
    const rec = recordById(selectedRecordId);
    if (rec) return renderRecordDetail(rec);
    selectedRecordId = null;
  }

  const kindIdx = Math.max(0, RECORD_KINDS.findIndex(k => k[0] === pipelineKind));
  const [, pluralLabel, singleLabel] = RECORD_KINDS[kindIdx];
  const ofKind = S.records.filter(r => r.kind === pipelineKind);

  const stageCounts = new Map();
  let unstaged = 0;
  for (const r of ofKind) {
    if (r.stage) stageCounts.set(r.stage, (stageCounts.get(r.stage) || 0) + 1);
    else unstaged++;
  }
  const stages = [...stageCounts.entries()];
  if (pipelineStage !== '__all__' && pipelineStage !== '__none__' && !stageCounts.has(pipelineStage)) {
    pipelineStage = '__all__';
  }
  const filtered = ofKind.filter(r => {
    if (pipelineStage === '__all__') return true;
    if (pipelineStage === '__none__') return !r.stage;
    return r.stage === pipelineStage;
  });

  const stagePills = ofKind.length && (stages.length > 0)
    ? '<div class="pills" role="group" aria-label="Filter by stage">' +
        '<button type="button" class="pillbtn" aria-pressed="' + (pipelineStage === '__all__') + '" data-do="pipeStage:__all__">All stages · ' + ofKind.length + '</button>' +
        stages.map(([st, cnt]) =>
          '<button type="button" class="pillbtn" aria-pressed="' + (pipelineStage === st) + '" data-do="pipeStage:' + esc(encodeURIComponent(st)) + '">' + esc(st) + ' · ' + cnt + '</button>'
        ).join('') +
        (unstaged ? '<button type="button" class="pillbtn" aria-pressed="' + (pipelineStage === '__none__') + '" data-do="pipeStage:__none__">No stage · ' + unstaged + '</button>' : '') +
      '</div>'
    : '';

  const header = '<div class="head"><h1>Pipeline</h1><div class="head-actions">' +
    chooser(RECORD_KINDS.map(k => k[1]), kindIdx, 'pipeKind') +
    act('newRecord:' + pipelineKind, 'New ' + singleLabel.toLowerCase(), 'btn pri', 'add') +
    '</div></div>';

  if (!filtered.length) {
    return header + stagePills +
      '<section class="card blank">' +
        '<div class="avatar v2">' + I('Pipeline') + '</div>' +
        '<h2>No ' + esc(pluralLabel.toLowerCase()) + ' yet.</h2>' +
        '<p>Connect deals to companies, people and activity. Connected agents can choose any stage freely.</p>' +
        act('newRecord:' + pipelineKind, 'Create ' + singleLabel.toLowerCase(), 'btn pri', 'add') +
      '</section>';
  }

  const col2Head = pipelineKind === 'company' ? 'Linked deals' : 'Company / Parent';
  const rowsHtml = filtered.map(r => {
    const parent = recordById(r.parent_id);
    const children = S.records.filter(x => x.parent_id === r.id);
    const allContactIds = r.contact_ids || [];
    const people = allContactIds.map(loadedContactById).filter(Boolean);
    const unloadedPeople = allContactIds.length - people.length;
    const unloadedParentLabel = r.parent_title || 'Linked record';
    const col2 = pipelineKind === 'company'
      ? (children.length ? esc(children.length + ' linked record' + (children.length === 1 ? '' : 's')) : '<span class="muted">—</span>')
      : (parent
          ? act('goRecord:' + parent.id, esc(parent.title), 'link')
          : (r.parent_id
              ? '<span class="muted" title="' + esc(r.parent_id) + '">' + esc(unloadedParentLabel) + '</span>'
              : esc(people[0]?.company || '—')));
    const peopleText = people.length
      ? people.slice(0, 2).map(p => p.name).join(', ') +
        (people.length > 2 ? ' +' + (people.length - 2) : '') +
        (unloadedPeople > 0 ? ' (+' + unloadedPeople + ' unloaded)' : '')
      : (unloadedPeople > 0 ? unloadedPeople + ' linked (unloaded)' : '—');
    return '<tr>' +
      '<td>' + act('openRecord:' + r.id, esc(r.title), '') +
        '<small class="phone">' + esc(parent ? parent.title : (r.parent_id ? unloadedParentLabel : (people[0]?.name || ''))) + '</small></td>' +
      '<td>' + col2 + '</td>' +
      '<td>' + (people.length === 1 && unloadedPeople === 0 ? act('goContact:' + people[0].id, esc(people[0].name), 'link') : esc(peopleText)) + '</td>' +
      '<td>' + (r.stage ? tag(r.stage) : '<span class="muted">Unstaged</span>') + '</td>' +
      '<td class="tiny">' + esc(fmtShortTime(r.updated_at)) + '</td>' +
      '<td>' + act('openRecord:' + r.id, I('right'), '', '', 'aria-label="Open ' + esc(r.title) + '"') + '</td>' +
    '</tr>';
  }).join('');

  return header + stagePills +
    '<table class="record"><thead><tr><th>' + esc(singleLabel) + '</th><th>' + esc(col2Head) + '</th><th>People</th><th>Stage</th><th>Updated</th><th></th></tr></thead><tbody>' +
    rowsHtml + '</tbody></table>';
}

function renderRecordDetail(r) {
  const parent = recordById(r.parent_id);
  const children = S.records.filter(x => x.parent_id === r.id);
  const allContactIds = r.contact_ids || [];
  const people = allContactIds.map(contactById).filter(Boolean);
  const unloadedContactIds = allContactIds.filter(id => !contactById(id));
  const props = Object.entries(r.properties || {});
  const contactSet = new Set(allContactIds);
  const relatedEvents = S.events.filter(e =>
    e.detail?.id === r.id || (e.contact_id && contactSet.has(e.contact_id))
  );

  const propsHtml = props.length
    ? '<div class="propgrid">' + props.map(([k, v]) =>
        '<div class="propitem"><small>' + esc(humanize(k)) + '</small><strong>' +
        esc(typeof v === 'object' ? JSON.stringify(v) : String(v)) + '</strong></div>'
      ).join('') + '</div>'
    : '';

  const parentHtml = parent
    ? '<h3>' + (parent.kind === 'company' ? 'Company' : 'Parent record') + '</h3>' +
      '<div class="card">' + act('openRecord:' + parent.id,
        I(parent.kind === 'company' ? 'building' : 'Pipeline') +
        '<span class="grow"><strong>' + esc(parent.title) + '</strong><small>' + esc(humanize(parent.kind)) + (parent.stage ? ' · ' + esc(parent.stage) : '') + '</small></span>' +
        I('right'),
        'row'
      ) + '</div>'
    : (r.parent_id
        ? '<h3>' + (r.parent_kind === 'company' ? 'Company' : 'Parent record') + '</h3>' +
          '<div class="card"><div class="row">' +
            I(r.parent_kind === 'company' ? 'building' : 'Pipeline') +
            '<span class="grow"><strong>' + esc(r.parent_title || 'Outside loaded 200 records') + '</strong><small>' +
              (r.parent_kind ? esc(humanize(r.parent_kind)) + ' · ' : '') + 'Outside loaded 200 records · <span class="mono">' + esc(r.parent_id) + '</span></small></span>' +
            chip('Preserved') +
          '</div></div>'
        : '');

  const peopleHtml = '<h3>Connected people (' + allContactIds.length + ')</h3>' +
    (allContactIds.length
      ? '<div class="card">' +
          people.map(c =>
            act('goContact:' + c.id,
              avatar(c.name, c.id, 'small') +
              '<span class="grow"><strong>' + esc(c.name) + '</strong><small>' + esc(c.company ? c.company + ' · ' : '') + esc(emailLabel(c)) + '</small></span>' +
              (c.suppressed ? chip('Suppressed', 'stop') : '') +
              I('right'),
              'row'
            )
          ).join('') +
          unloadedContactIds.map(cid =>
            act('goContact:' + cid,
              '<span class="eventicon">' + I('People') + '</span>' +
              '<span class="grow"><strong>Contact outside loaded 500</strong><small class="mono">' + esc(cid) + '</small></span>' +
              chip('Preserved') +
              I('right'),
              'row'
            )
          ).join('') +
        '</div>'
      : '<p class="muted">No people linked yet. Click Edit to link contacts.</p>');

  const childrenHtml = '<div class="section"><h2>Linked records (' + children.length + ')</h2>' +
    act('newChildRecord:' + r.id, 'Add linked record', 'link', 'add') + '</div>' +
    (children.length
      ? '<div class="card">' + children.map(ch =>
          act('openRecord:' + ch.id,
            I('Pipeline') +
            '<span class="grow"><strong>' + esc(ch.title) + '</strong><small>' + esc(humanize(ch.kind)) + (ch.stage ? ' · ' + esc(ch.stage) : '') + '</small></span>' +
            I('right'),
            'row'
          )
        ).join('') + '</div>'
      : '<p class="muted">No child deals, tasks, meetings or tickets attached yet.</p>');

  return '<div class="head">' +
      '<div><div class="line" style="flex-wrap:wrap">' + chip(humanize(r.kind), 'good') + (r.stage ? tag(r.stage) : '') + '</div>' +
      '<h1 style="margin-top:8px">' + esc(r.title) + '</h1>' +
      '<small>Version ' + esc(r.version) + ' · Updated ' + esc(fmtDateTime(r.updated_at)) + '</small></div>' +
      '<div class="head-actions">' + act('editRecord:' + r.id, 'Edit ' + humanize(r.kind).toLowerCase(), 'btn pri', 'edit') + '</div>' +
    '</div>' +
    (r.notes ? '<div class="summary"><h3>Notes</h3><p style="white-space:pre-line">' + esc(r.notes) + '</p></div>' : '') +
    propsHtml +
    '<div class="col2"><div>' + parentHtml + childrenHtml + '</div><div>' + peopleHtml + '</div></div>' +
    sectionHead('Connected activity') +
    renderEventRows(relatedEvents.slice(0, 25));
}

// ---------- Screen 5: Activity ----------

function renderEventRows(list) {
  if (!list.length) return '<div class="empty">No activity matches this view yet.</div>';
  return '<div class="events">' + list.map(e => {
    const info = describeEvent(e);
    const c = contactById(e.contact_id);
    return act(
      'eventDetail:' + e.id,
      '<span class="eventicon">' + I(info.icon) + '</span>' +
      '<span class="grow">' +
        '<strong>' + esc(info.title) + '</strong>' +
        '<small>' + esc(e.actor) + (e.actor_human ? ' (Owner)' : '') + (c && page !== 'People' ? ' · ' + esc(c.name) : '') + ' · ' + esc(fmtShortTime(e.created_at)) + '</small>' +
        (info.summary ? '<div class="evidence-line">' + esc(info.summary) + '</div>' : '') +
      '</span>' +
      I('right'),
      'row'
    );
  }).join('') + '</div>';
}

function activityView() {
  const actorOpts = [
    ['__all__', 'Everyone'],
    ['__owner__', 'Owner (' + S.actor + ')'],
    ...S.agents.map(a => ['agent:' + a.id, a.name]),
    ['__inbound__', 'Customer replies']
  ];
  const catOpts = [
    ['__all__', 'All categories'],
    ['messages', 'Messages & decisions'],
    ['campaigns', 'Campaigns & plans'],
    ['people', 'People & consent'],
    ['pipeline', 'Pipeline'],
    ['settings', 'Permissions & grants']
  ];

  const filtered = S.events.filter(e => {
    if (activityActor === '__owner__' && !e.actor_human) return false;
    if (activityActor === '__inbound__' && e.kind !== 'message.inbound') return false;
    if (activityActor.startsWith('agent:') && e.actor_id !== activityActor.slice(6)) return false;
    const info = describeEvent(e);
    if (activityCategory !== '__all__' && info.cat !== activityCategory) return false;
    if (activityQuery.trim()) {
      const q = activityQuery.trim().toLowerCase();
      const c = contactById(e.contact_id);
      const hay = [info.title, info.summary, e.kind, e.actor, c?.name, JSON.stringify(e.detail || {})].join(' ').toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });

  return '<div class="head"><h1>Activity</h1></div>' +
    '<div class="filterbar">' +
      '<div class="finder">' + I('search') + '<input type="search" id="activitySearch" aria-label="Filter activity" placeholder="Filter events, people or evidence…" value="' + esc(activityQuery) + '"></div>' +
      '<select id="activityActor" aria-label="Filter by actor">' + actorOpts.map(([v, l]) => '<option value="' + esc(v) + '" ' + (activityActor === v ? 'selected' : '') + '>' + esc(l) + '</option>').join('') + '</select>' +
      '<select id="activityCategory" aria-label="Filter by category">' + catOpts.map(([v, l]) => '<option value="' + esc(v) + '" ' + (activityCategory === v ? 'selected' : '') + '>' + esc(l) + '</option>').join('') + '</select>' +
    '</div>' +
    renderEventRows(filtered);
}

// ---------- Screen 6: Settings ----------

function selectWorkspace(id) {
  if (!id || typeof id !== 'string') return;
  // A new document discards contact caches, pending selections and editor state.
  window.CometMandates?.close();
  sessionStorage.setItem('comet.workspace', id);
  location.reload();
}

async function tenantCall(action, payload = {}) {
  const result = await apiFetch('/api/tenants', { request_id: crypto.randomUUID(), ...payload, action }, true);
  if (action === 'accept_transfer') location.reload();
  else if (['brand', 'agent_create', 'invite', 'revoke', 'transfer', 'agent_link', 'agent_unlink'].includes(action)) await refresh(false);
  return result;
}

async function showAgentAccess() {
  const t = S.tenant;
  const links = (await tenantCall('agent_links')).items;
  const destinations = t.workspaces.filter(w => w.id !== t.current && w.role === 'owner' && w.organization_id === t.organization.id);
  const agents = S.agents.filter(a => a.enabled);
  const options = rows => rows.map(row => '<option value="' + esc(row.id) + '">' + esc(row.name) + '</option>').join('');
  openDialog('Agent workspaces',
    '<p>Link an agent to another client with read-only access. Manage its permissions in that workspace.</p>' +
    (destinations.length && agents.length ?
      '<form id="linkAgent"><label>Agent<select name="agent_id">' + options(agents) + '</select></label>' +
      '<label>Client workspace<select name="workspace_id">' + options(destinations) + '</select></label>' +
      '<button class="btn pri" type="submit">Link agent</button></form>' :
      '<p class="muted">Add a second workspace and an active agent to link access.</p>') +
    links.map(l => '<div class="row"><span class="grow">' + esc(l.name) + ' · ' + esc(l.workspace) + '</span>' +
      act('unlinkAgent:' + l.agent_id + ':' + l.workspace_id, 'Revoke', 'btn') + '</div>').join('') +
    '<p class="error" role="alert" id="formError"></p>');
}

async function showSenderSetup() {
  const sender = await tenantCall('sender_status');
  openDialog('Newsletter domain',
    '<p>Choose a sender for this workspace. Domain verification does not enable delivery.</p>' +
    '<form id="senderDomain"><label>Sender email<input name="from_address" type="email" required placeholder="news@company.com" value="' + esc(sender.from_address || '') + '"></label>' +
    '<button class="btn pri" type="submit">Save sender</button></form>' +
    '<div class="row"><span class="grow">' + esc(sender.domain || 'No domain') + '</span>' + esc(sender.status || '') + '</div>' +
    (sender.records || []).map(r => '<p class="mono wrap">' + esc([r.type,r.name,r.value,r.priority].filter(Boolean).join(' · ')) + '</p>').join('') +
    (sender.configured && sender.domain ? act('verifyDomain','Verify DNS','btn') :
      '<p class="muted">Verification requires a configured Resend domain connection and access to your DNS.</p>') +
    '<p class="error" role="alert" id="formError"></p>');
}

function settingsView() {
  const out = outreachState();
  const activeGrantsCount = out ? outreachGrants().filter(g => g.status === 'active').length : 0;
  const tabLabels = [
    'Connected agents · ' + S.agents.length,
    'Accounts & Unipile · ' + S.senders.length,
    'Goals · ' + S.goals.length
  ];
  if (out) {
    tabLabels.push('Outreach authority' + (activeGrantsCount ? ' · ' + activeGrantsCount : ''));
  }
  const activeTab = out ? settingsTab : (settingsTab > 2 ? 0 : settingsTab);
  const tabs = chooser(tabLabels, activeTab, 'setTab');
  const header = '<div class="head"><h1>Settings</h1><div class="head-actions">' + act('intelligence','Intelligence','btn sm') + act('helpdesk','Help & support','btn sm') + tabs + '</div></div>';
  if (activeTab === 0) return header + (S.tenant?.organization.owner ? act('agentMandates', 'Agent permissions', 'btn') : '') + (S.tenant?.organization.owner && S.tenant.organization.kind === 'agency' ? act('agentLinks', 'Agent workspaces', 'btn') : '') + externalClientsTab();
  if (activeTab === 1) return header + (['owner','admin'].includes(S.tenant?.role) ? act('setupDomain', 'Newsletter domain', 'btn') : '') + accountsTab();
  if (activeTab === 3 && out) return header + outreachAuthorityTab();
  return header + goalsTab();
}

function switchRow(doKey, label, desc, checked, disabled = false) {
  return '<div class="row">' +
    '<span class="grow"><strong>' + esc(label) + '</strong><small>' + esc(desc) + '</small></span>' +
    '<button type="button" role="switch" aria-label="' + esc(label) + '" aria-checked="' + Boolean(checked) + '" data-do="' + esc(doKey) + '" ' + (disabled ? 'disabled' : '') + '></button>' +
  '</div>';
}

function externalClientsTab() {
  if (!S.agents.length) {
    return '<section class="card blank"><div class="avatar v2">' + I('Agents') + '</div><h2>No connected agents registered.</h2><p>Create an external MCP client credential from the CLI with <code>comet agent WORKSPACE_UUID NAME</code>.</p></section>';
  }

  const ag = agentById(selectedAgentId) || S.agents[0];
  selectedAgentId = ag.id;

  const eff = computeAgentEffectiveStatus(ag);
  const restricted = isRestrictedLiveMode();

  const picker = S.agents.length > 1
    ? '<div class="pills" role="group" aria-label="Select external client">' + S.agents.map(a => {
        const pillState = !a.enabled
          ? 'Access off'
          : (a.send_mode === 'deny' ? 'Blocked' : autonomyModeLabel(agentAutonomyMode(a)));
        return '<button type="button" class="pillbtn" aria-pressed="' + (a.id === ag.id) + '" data-do="selectAgent:' + a.id + '">' +
          esc(a.name) + ' · ' + esc(pillState) + '</button>';
      }).join('') + '</div>'
    : '';

  const modeCardsHtml = AUTONOMY_MODES.map(m => {
    const isActive = !eff.isBlocked && eff.savedMode === m.id;
    const isSavedWhileBlocked = eff.isBlocked && eff.savedMode === m.id;
    const titleText = m.id === 'autonomous' && restricted ? 'Autonomous (restricted)' : m.label;
    const badgeText = isSavedWhileBlocked ? 'Saved' : '';
    const tabIdx = (isActive || isSavedWhileBlocked || (!eff.isBlocked && m.id === 'review' && !AUTONOMY_MODES.some(x => x.id === eff.savedMode))) ? 0 : -1;
    const cardCls = 'mode-card' +
      (isSavedWhileBlocked ? ' is-saved' : '') +
      (eff.isBlocked && !isSavedWhileBlocked ? ' is-blocked-dim' : '');
    return '<button type="button" role="radio" class="' + cardCls + '"' +
      ' data-do="selectAutonomyMode:' + m.id + '"' +
      ' data-autonomy-mode="' + m.id + '"' +
      ' aria-checked="' + isActive + '"' +
      ' aria-describedby="mode-desc-' + m.id + '"' +
      ' tabindex="' + tabIdx + '">' +
      '<span class="mode-card-top">' +
        '<span class="mode-radio" aria-hidden="true"></span>' +
        '<span class="mode-card-title">' + esc(titleText) + '</span>' +
        (badgeText ? '<span class="mode-card-badge">' + esc(badgeText) + '</span>' : '') +
      '</span>' +
      '<span class="mode-card-desc" id="mode-desc-' + m.id + '">' + esc(m.summary) + '</span>' +
    '</button>';
  }).join('');

  const modeWarningsHtml = eff.warnings.length
    ? '<div class="mode-warnings">' + eff.warnings.map(w =>
        '<div class="notice' + (w.tone === 'info' ? ' info' : (w.tone === 'danger' ? ' danger' : '')) + '" role="status">' +
          '<strong>' + esc(w.title) + ':</strong> ' + esc(w.text) +
        '</div>'
      ).join('') + '</div>'
    : '';

  const linkedinNoteHtml = '<div class="linkedin-note">' +
    I('shield') +
    '<span>' + esc(eff.linkedinText) + '</span>' +
  '</div>';

  const blockDesc = eff.isBlocked
    ? 'Messaging is blocked. Saved ' + autonomyModeLabel(eff.savedMode) + ' preference stays inactive until you turn this off or select a mode above.'
    : 'Pause messaging and keep this choice for later.';

  const administeredByNames = (ag.administered_by || []).map(id => agentById(id)?.name).filter(Boolean);
  const others = S.agents.filter(x => x.id !== ag.id);
  const canBeDelegate = (ag.administered_by || []).length === 0;

  const grantsCard = others.length
    ? '<div class="card">' + others.map(other => {
        const granted = (ag.administers || []).includes(other.id);
        const otherIsAdmin = (other.administers || []).length > 0;
        const blocked = !granted && (!canBeDelegate || otherIsAdmin);
        const reason = !canBeDelegate
          ? ag.name + ' is administered by another client (no delegation chains).'
          : otherIsAdmin
            ? other.name + ' already administers another client (no delegation chains).'
            : 'Allow ' + ag.name + ' to lower or adjust ' + other.name + '’s permissions within its own ceiling.';
        return '<div class="row grant-row">' +
          '<span class="grow"><strong>' + esc(other.name) + '</strong><small>' + esc(reason) + '</small></span>' +
          '<button type="button" role="switch" aria-label="Delegate ' + esc(other.name) + ' to ' + esc(ag.name) + '" aria-checked="' + granted + '" data-do="toggleGrant:' + ag.id + ':' + other.id + ':' + (!granted) + '" ' + (blocked ? 'disabled' : '') + '></button>' +
        '</div>';
      }).join('') + '</div>'
    : '<p class="muted">Add a second external client to configure delegated administration grants.</p>';

  const clientEvents = S.events.filter(e => e.actor_id === ag.id).slice(0, 5);
  const availLine = ag.last_active_at
    ? 'Last active ' + fmtDateTime(ag.last_active_at)
    : 'No recorded activity yet';
  const wakeLine = ag.pending_wakeups > 0
    ? ag.pending_wakeups + ' reminder(s) queued (' + ag.due_wakeups + ' due)'
    : 'No reminders queued';

  return '<div class="group">' + picker +
    '<div class="line">' +
      '<span class="avatar v2">' + I('Agents') + '</span>' +
      '<div class="grow"><h2>' + esc(ag.name) + '</h2><small>External MCP client · ' + esc(availLine) + '</small></div>' +
      tag(ag.enabled ? 'Access enabled' : 'Access disabled', ag.enabled ? '' : 'stop') +
    '</div>' +

    '<div class="card access" style="margin-top:20px">' +
      '<div class="autonomy-block">' +
        '<div class="autonomy-head">' +
          '<div>' +
            '<strong id="autonomyModeLabel">Outreach autonomy</strong>' +
            '<small id="autonomyModeHint">Choose what ' + esc(ag.name) + ' can do without asking you.</small>' +
          '</div>' +
          chip(eff.isBlocked ? 'Blocked (override)' : autonomyModeLabel(eff.savedMode), eff.isBlocked ? 'stop' : (eff.savedMode === 'review' ? '' : 'good')) +
        '</div>' +
        '<div class="mode-grid" id="autonomyModeGroup" role="radiogroup" aria-labelledby="autonomyModeLabel" aria-describedby="autonomyModeHint">' +
          modeCardsHtml +
        '</div>' +
        modeWarningsHtml +
        linkedinNoteHtml +
      '</div>' +
      '<div class="row block-row' + (eff.isBlocked ? ' is-blocked' : '') + '">' +
        '<span class="grow">' +
          '<span class="line" style="flex-wrap:wrap"><strong>Block all messaging</strong>' + (eff.isBlocked ? chip('Blocked', 'stop') : '') + '</span>' +
          '<small>' + esc(blockDesc) + '</small>' +
        '</span>' +
        '<button type="button" role="switch" id="blockMessagingSwitch" aria-label="Block all messaging" aria-checked="' + eff.isBlocked + '" data-do="toggleBlockMessaging"></button>' +
      '</div>' +
    '</div>' +

    sectionHead('Permissions') +
    '<div class="card access">' +
      switchRow('togglePerm:enabled', 'Workspace access', 'Turn off to stop ' + ag.name + ' from reading or acting.', ag.enabled) +
      switchRow('togglePerm:can_write', 'Record changes', 'Create and update people, records, audiences, campaigns and plans.', ag.can_write) +
      switchRow('togglePerm:can_publish', 'Newsletters', 'Request editions for opted-in subscribers.', ag.can_publish) +
    '</div>' +
    '<div class="statuspair">' +
      '<div class="statusbox">' +
        '<small class="kicker">Access · Harksome policy</small>' +
        '<div class="line">' + tag(ag.enabled ? 'Access enabled' : 'Access disabled', ag.enabled ? '' : 'stop') + '</div>' +
        '<p>Controls whether Harksome accepts MCP API requests from ' + esc(ag.name) + '. Revoking access applies on its very next request.</p>' +
      '</div>' +
      '<div class="statusbox sub">' +
        '<small class="kicker">Availability · External runner</small>' +
        '<div class="line">' + tag('Not hosted by Harksome', 'muted') + '</div>' +
        '<p>' + esc(availLine) + ' · ' + esc(wakeLine) + '. Harksome hosts no models and cannot start, stop or detect live external sessions.</p>' +
      '</div>' +
    '</div>' +

    '<div class="summary effective-box" id="effectiveAccessSummary">' +
      '<div class="effective-head">' +
        '<h3>Effective access</h3>' +
        chip(eff.statusChip.label, eff.statusChip.cls) +
      '</div>' +
      '<p>' + esc(eff.summary) + '</p>' +
      '<div class="effective-facts">' +
        '<div class="effective-fact"><small>Messaging policy</small><strong>' + esc(eff.messagingFact) + '</strong></div>' +
        '<div class="effective-fact"><small>External delivery</small><strong>' + esc(eff.deliveryFact) + '</strong></div>' +
        '<div class="effective-fact"><small>LinkedIn</small><strong>' + esc(eff.linkedinFact) + '</strong></div>' +
        '<div class="effective-fact"><small>' + (eff.hasOutreach ? 'Outreach grants' : 'Newsletters') + '</small><strong>' + esc(eff.grantsFact) + '</strong>' +
          (eff.hasOutreach ? act('goOutreachSettings', 'Manage grants' + I('right'), 'link') : '') +
        '</div>' +
      '</div>' +
    '</div>' +

    sectionHead('Delegated administration grants') +
    (administeredByNames.length
      ? '<div class="notice info">' + esc(ag.name) + ' is currently administered by <strong>' + esc(administeredByNames.join(', ')) + '</strong>. Owner decisions still outrank delegated changes.</div>'
      : '') +
    grantsCard +
    '<p class="meta" style="margin-top:10px">Delegates never gain approval rights. Plan and message approvals always require an owner.</p>' +

    sectionHead('Recent actions by ' + ag.name) +
    renderEventRows(clientEvents) +
  '</div>';
}

function safeExternalUrl(raw) {
  try {
    const u = new URL(String(raw || ''));
    if (u.username || u.password) return null;
    if (u.protocol === 'https:') return u.toString();
    if (u.protocol === 'http:' && ['127.0.0.1', 'localhost', '[::1]', '::1'].includes(u.hostname)) return u.toString();
  } catch {}
  return null;
}

function unipileBlockerLabel(code) {
  return {
    live_providers_disabled: isLiveTestMode()
      ? 'Live outreach is locked off for this sender (live_providers_disabled).'
      : 'Live outreach is locked off in this release (live_providers_disabled).',
    credential_ref_missing: 'Set a workspace-allowlisted env:UNIPILE_<ALIAS> ref in Edit before connecting.',
    credential_ref_not_unipile_alias: 'Credential ref must use a dedicated env:UNIPILE_<ALIAS> alias without _API_KEY/_DSN/_WEBHOOK_SECRET/_NOTIFY_URL suffixes.',
    credential_ref_not_allowlisted: 'Server credential alias is not allowlisted for this workspace in COMET_UNIPILE_WORKSPACE_ALLOWLIST.',
    account_not_connected: 'No Unipile account connected yet.',
    account_connecting: 'Hosted Auth connection is awaiting authenticated callback completion.',
    account_credentials_required: 'Provider credentials or checkpoint expired — reconnect required.',
    account_stopped: 'Unipile account is stopped — sync status or reconnect.',
    account_restricted: 'Provider restricted this account — reconnect required.',
    account_disconnected: 'Account is disconnected.',
    channel_unsupported: 'This channel is unsupported on the Unipile adapter (email and linkedin only).',
    provider_type_channel_mismatch: 'Connected Unipile account type does not match this sender channel.',
    sender_identity_mismatch: 'Connected provider mailbox or LinkedIn identity does not match this sender address.',
    sender_disabled: 'Sender is disabled. Enable it once credentials are allowlisted and the account is ready.',
    sender_route_not_authorized: 'This sender is connected for sync only. No test recipient is authorized.',
    sender_not_allowlisted: 'This sender is not authorized for restricted live test routing on the server.',
    workspace_not_allowlisted: 'This workspace is not authorized for restricted live test routing on the server.',
    unipile_v2_disabled: 'Unipile V2 mode is not enabled on the server (COMET_UNIPILE_V2=1).'
  }[code] || humanize(code);
}

function unipileDeliveryChip(s, readiness) {
  const blockers = Array.isArray(readiness?.blockers) ? readiness.blockers : [];
  const prospectsLive = isProspectOutreachEnabled();
  if (readiness?.ready_for_delivery) {
    return chip(prospectsLive ? 'Live ready' : (isLiveTestMode() ? 'Live test ready (restricted)' : 'Ready for delivery'), 'good');
  }
  if (blockers.includes('live_providers_disabled')) {
    return chip('Delivery locked (live off)', 'hold');
  }
  if (unipileCanEnable(s) && !s.enabled) {
    return chip(prospectsLive ? 'Ready to enable (live)' : 'Ready to enable (live test)', 'hold');
  }
  if (!s.enabled && isLiveTestMode()) {
    return chip('Disabled (setup incomplete)', 'hold');
  }
  return chip(prospectsLive ? 'Not ready for live delivery' : (isLiveTestMode() ? 'Not ready for live test' : 'Delivery locked (live off)'), 'hold');
}

function unipileConnectionMeta(status) {
  return {
    connected: { label: 'Connected', cls: '' },
    connecting: { label: 'Connecting', cls: 'hold' },
    reconnect_required: { label: 'Reconnect required', cls: 'stop' },
    disconnected: { label: 'Disconnected', cls: 'muted' },
    not_connected: { label: 'Not connected', cls: 'muted' },
    simulation_only: { label: 'Simulation only', cls: 'hold' }
  }[status] || { label: humanize(status || 'not_connected'), cls: 'muted' };
}

function unipileViewForSender(s) {
  const fromCmd = unipileAccountsBySender.get(s.id) || null;
  const snapAcc = s.unipile_account || null;
  const cmdAcc = fromCmd?.account || null;
  const account = cmdAcc || snapAcc
    ? { ...(snapAcc || {}), ...(cmdAcc || {}), last_error_detail: cmdAcc?.last_error_detail ?? snapAcc?.last_error_detail ?? null }
    : null;
  const readiness = fromCmd?.readiness || s.readiness || null;
  return { account, readiness, openSessions: s.open_connect_sessions || 0 };
}

function accountsTab() {
  const sim = S.simulation || {};
  const prospectsLive = isProspectOutreachEnabled();
  const liveMode = isLiveTestMode();
  const banner = prospectsLive
    ? '<div class="notice info">' +
        '<strong>Live prospect outreach is enabled.</strong> ' +
        'Live senders: ' + esc(sim.live_senders ?? 0) +
        ' · Reply ingestion: ' + esc(humanize(sim.reply_ingestion || 'not_connected')) +
        ' · Delivery worker: ' + esc(humanize(sim.worker_dispatch || 'not_connected')) + '. ' +
        'Unipile accounts use workspace-allowlisted server aliases (<span class="mono">env:UNIPILE_ALIAS</span>) only — never raw secrets or passwords. ' +
        'Only verified, enabled senders authorized by server grants and policy can deliver externally.' +
      '</div>'
    : (liveMode
        ? '<div class="notice info">' +
            '<strong>Unipile V2 live TEST mode is ' + (sim.external_delivery ? 'active' : 'available') + ' (restricted).</strong> ' +
            'Live senders: ' + esc(sim.live_senders ?? 0) +
            ' · Reply ingestion: ' + esc(humanize(sim.reply_ingestion || 'not_connected')) +
            ' · Delivery worker: ' + esc(humanize(sim.worker_dispatch || 'not_connected')) + '. ' +
            'LinkedIn and email campaigns can reach approved test recipients only. Harksome blocks other recipients on live senders. ' +
            'Unipile accounts use workspace-allowlisted server aliases (<span class="mono">env:UNIPILE_ALIAS</span>) only — never raw secrets or passwords. ' +
            (isUnipileV2()
              ? 'Import an existing account that matches the sender address. Only verified senders with an approved recipient can be enabled.'
              : 'Add and sign in via Hosted Auth, then enable a verified ready sender.') +
          '</div>'
        : '<div class="notice info">' +
            '<strong>Real outreach is OFF (Simulation mode).</strong> ' +
            'Live senders: ' + esc(sim.live_senders ?? 0) +
            ' · Reply ingestion: ' + esc(humanize(sim.reply_ingestion || 'not_connected')) +
            ' · Delivery worker: ' + esc(humanize(sim.worker_dispatch || 'not_connected')) + '. ' +
            'Unipile accounts use workspace-allowlisted server aliases (<span class="mono">env:UNIPILE_ALIAS</span>) only — never raw secrets or passwords — and stay disabled until live delivery is separately authorized.' +
          '</div>');

  const hasUnipile = S.senders.some(s => s.provider === 'unipile');
  const head = '<div class="section"><h2>Sender &amp; Unipile accounts</h2><div class="tools">' +
    (hasUnipile ? act('refreshUnipileAccounts', 'Refresh Unipile status', 'btn sm', 'refresh') : '') +
    (mailboxSetup && mailboxSetup === S.workspace_id ? act('connectMailbox', 'Connect email mailbox', 'btn sm', 'plug') : '') +
    act('newSender', 'Add account', 'btn pri sm', 'add') +
  '</div></div>';

  if (!S.senders.length) {
    return '<div class="group">' + banner + head +
      '<section class="card blank">' +
        '<div class="avatar v2">' + I('plug') + '</div>' +
        '<h2>No sender accounts configured.</h2>' +
        '<p>' + (prospectsLive
          ? 'Add a simulated sender to prepare campaign schedules, or connect a Unipile account for live delivery.'
          : (liveMode
              ? 'Add a simulated sender to prepare campaign schedules, or import an existing Unipile account for restricted live test delivery (approved LinkedIn and email test recipients only).'
              : 'Add a simulated sender to prepare campaign schedules, or register a disabled Unipile account reference for Hosted Auth management.')) + '</p>' +
        act('newSender', 'Add sender account', 'btn pri', 'add') +
      '</section></div>';
  }

  const list = S.senders.map(s => {
    const availCls = s.availability === 'live' ? '' : (s.availability === 'simulation_only' ? 'hold' : 'stop');
    const availLabel = s.availability === 'simulation_only'
      ? 'Simulation only'
      : (s.availability === 'live'
          ? (prospectsLive ? 'Live' : (isLiveTestMode() ? 'Live test (restricted)' : 'Live'))
          : humanize(s.availability));
    const isUnipile = s.provider === 'unipile';

    if (!isUnipile) {
      return '<article class="card sender-card">' +
        '<div class="plan-top">' +
          '<div>' +
            '<div class="line" style="flex-wrap:wrap">' +
              '<h3>' + esc(s.name) + '</h3>' +
              chip('Simulation', 'good') +
              chip(humanize(s.channel)) +
            '</div>' +
            '<small style="margin-top:6px">' + esc(s.address) +
              (s.daily_limit != null ? ' · Limit: ' + esc(s.daily_limit) + '/24h' : '') +
              (s.credential_ref ? ' · Credential ref: <span class="mono">' + esc(s.credential_ref) + '</span>' : '') +
              ' · v' + esc(s.version) + '</small>' +
          '</div>' +
          '<div class="tools">' +
            tag(availLabel, availCls) +
            act('editSender:' + s.id, 'Edit', 'btn sm', 'edit') +
            act('viewHistory:sender:' + s.id, 'History', 'btn sm', 'history') +
          '</div>' +
        '</div>' +
      '</article>';
    }

    const { account, readiness, openSessions } = unipileViewForSender(s);
    const connMeta = unipileConnectionMeta(readiness?.connection_status || 'not_connected');
    const isChannelSupported = ['email', 'linkedin'].includes(s.channel);
    const hasActiveAccount = Boolean(account && !account.disconnected_at && account.status !== 'deleted');
    const credsReady = readiness ? Boolean(readiness.credentials_configured) : Boolean(s.credential_ref);
    const canConnect = !hasActiveAccount && Boolean(s.credential_ref) && credsReady && isChannelSupported;
    const canImport = isUnipileV2() && !hasActiveAccount && !s.enabled && Boolean(s.credential_ref) && Boolean(readiness?.credentials_configured) && isChannelSupported;
    const canReconnect = Boolean(account && account.status !== 'deleted' && s.credential_ref && credsReady && isChannelSupported);
    const canSync = Boolean(account && s.credential_ref && credsReady && isChannelSupported);
    const canEnableLive = !s.enabled && unipileCanEnable(s);
    const cmdErr = unipileErrors.get(s.id) || null;
    const blockers = readiness?.blockers || [];

    const accountMetaHtml = account
      ? '<div class="sender-meta">' +
          '<span>Account: <span class="mono">' + esc(account.provider_account_id) + '</span>' + (account.provider_type ? ' (' + esc(account.provider_type) + ')' : '') + '</span>' +
          '<span>State: ' + esc(humanize(account.status)) + (account.provider_status ? ' · ' + esc(account.provider_status) : '') + '</span>' +
          (account.last_synced_at ? '<span>Synced ' + esc(fmtDateTime(account.last_synced_at)) + '</span>' : '') +
          (account.reconnected_at ? '<span>Reconnected ' + esc(fmtDateTime(account.reconnected_at)) + '</span>' : '') +
          (account.disconnected_at ? '<span>Disconnected ' + esc(fmtDateTime(account.disconnected_at)) + '</span>' : (account.connected_at ? '<span>Connected ' + esc(fmtDateTime(account.connected_at)) + '</span>' : '')) +
        '</div>'
      : (openSessions > 0
          ? '<div class="sender-meta"><span>' + esc(openSessions) + ' open Hosted Auth session' + (openSessions === 1 ? '' : 's') + ' awaiting authenticated callback</span></div>'
          : '');

    const credChipLabel = readiness?.credentials_configured
      ? 'Alias allowlisted'
      : (blockers.includes('credential_ref_not_unipile_alias')
          ? 'Invalid Unipile alias'
          : (blockers.includes('credential_ref_not_allowlisted')
              ? 'Alias not allowlisted'
              : 'Env ref missing'));

    const readinessHtml = readiness
      ? '<div class="sender-readiness">' +
          chip(readiness.account_ready ? 'Account ready' : 'Account not ready', readiness.account_ready ? 'good' : (readiness.connection_status === 'reconnect_required' ? 'stop' : 'hold')) +
          unipileDeliveryChip(s, readiness) +
          chip(credChipLabel, readiness.credentials_configured ? 'good' : 'stop') +
          (openSessions > 0 ? chip(openSessions + ' pending session' + (openSessions === 1 ? '' : 's'), 'hold') : '') +
        '</div>' +
        (blockers.length
          ? '<ul class="blocker-list">' + blockers.map(b => '<li>' + I('alert') + '<span>' + esc(unipileBlockerLabel(b)) + '</span></li>').join('') + '</ul>'
          : '')
      : '';

    const persistedErrorHtml = (account?.last_error_code || account?.last_error_detail)
      ? '<div class="notice danger"><strong>Account error' + (account.last_error_code ? ' (' + esc(account.last_error_code) + ')' : '') + ':</strong> ' +
          esc(account.last_error_detail || humanize(account.last_error_code)) + '</div>'
      : '';

    const cmdErrorHtml = cmdErr
      ? '<div class="notice danger notice-row"><span><strong>' + esc(cmdErr.action) + ' failed:</strong> ' + esc(cmdErr.message) + '</span>' +
          act('dismissUnipileErr:' + s.id, 'Dismiss', 'link') + '</div>'
      : '';

    const connectDisabledTip = !isChannelSupported
      ? 'Unipile Hosted Auth supports email and linkedin only'
      : (!s.credential_ref
          ? 'Set an env:UNIPILE_<ALIAS> credential ref in Edit first'
          : (!credsReady
              ? (blockers.includes('credential_ref_not_unipile_alias')
                  ? 'Use a dedicated env:UNIPILE_<ALIAS> alias in Edit'
                  : 'Allowlist this env:UNIPILE_<ALIAS> for this workspace on the server first')
              : ''));
    const needsReconnect = readiness?.connection_status === 'reconnect_required';

    const unipileButtons = [
      !isUnipileV2() && !hasActiveAccount
        ? act('unipileConnect:' + s.id, 'Connect', 'btn sm pri', 'plug', canConnect ? '' : 'disabled title="' + esc(connectDisabledTip) + '"')
        : '',
      isUnipileV2() && !hasActiveAccount && !s.enabled
        ? act('unipileImport:' + s.id, 'Import existing', 'btn sm', 'plug', canImport ? '' : 'disabled title="' + esc(connectDisabledTip) + '"')
        : '',
      canEnableLive
        ? act('unipileEnable:' + s.id, prospectsLive ? 'Enable for live delivery' : 'Enable for live test', 'btn sm pri', 'check')
        : '',
      s.enabled
        ? act('unipileDisable:' + s.id, 'Disable sender', 'btn sm', 'pause')
        : '',
      !isUnipileV2() && account && account.status !== 'deleted'
        ? act('unipileReconnect:' + s.id, 'Reconnect', 'btn sm' + (needsReconnect ? ' pri' : ''), 'refresh', canReconnect ? '' : 'disabled title="' + esc(connectDisabledTip) + '"')
        : '',
      account
        ? act('unipileSync:' + s.id, 'Sync', 'btn sm', 'refresh', canSync ? '' : 'disabled title="' + esc(connectDisabledTip) + '"')
        : '',
      hasActiveAccount
        ? act('unipileDisconnect:' + s.id, 'Disconnect', 'btn sm red', 'stop')
        : '',
      openSessions > 0
        ? act('refreshHostedAuthStatus:' + s.id, 'Refresh Hosted Auth status', 'btn sm', 'refresh')
        : '',
      act('unipileInspect:' + s.id, 'Readiness & details', 'btn sm', 'shield'),
      act('editSender:' + s.id, 'Edit', 'btn sm', 'edit'),
      act('viewHistory:sender:' + s.id, 'History', 'btn sm', 'history')
    ].filter(Boolean).join('');

    return '<article class="card sender-card" data-sender-id="' + esc(s.id) + '">' +
      '<div class="plan-top">' +
        '<div>' +
          '<div class="line" style="flex-wrap:wrap">' +
            '<h3>' + esc(s.name) + '</h3>' +
            chip('Unipile') +
            chip(humanize(s.channel)) +
          '</div>' +
          '<small style="margin-top:6px">' + esc(s.address) +
            (s.daily_limit != null ? ' · Limit: ' + esc(s.daily_limit) + '/24h' : '') +
            (s.credential_ref ? ' · Credential ref: <span class="mono">' + esc(s.credential_ref) + '</span>' : ' · <span class="muted">No credential ref</span>') +
            ' · v' + esc(s.version) + '</small>' +
        '</div>' +
        '<div class="tools">' +
          tag(connMeta.label, connMeta.cls) +
          tag(availLabel, availCls) +
        '</div>' +
      '</div>' +
      accountMetaHtml +
      readinessHtml +
      persistedErrorHtml +
      cmdErrorHtml +
      '<div class="sender-actions">' + unipileButtons + '</div>' +
    '</article>';
  }).join('');

  return '<div class="group">' + banner + head + list + '</div>';
}

function goalsTab() {
  const anyEnabled = S.agents.some(a => a.enabled);
  const head = '<div class="section"><h2>Shared goals</h2>' +
    act('newGoal:', 'New goal', 'btn pri sm', 'add', anyEnabled ? '' : 'disabled title="Enable an external client first"') + '</div>';

  const body = S.goals.length
    ? S.goals.map(g => {
        const cls = g.status === 'active' ? '' : (g.status === 'paused' ? 'hold' : 'muted');
        return '<article class="card objective">' +
          '<div class="line">' + tag(humanize(g.status), cls) + '<span class="meta">· ' + esc(g.agent) + ' · v' + esc(g.version) + '</span></div>' +
          '<h2>' + esc(g.title) + '</h2>' +
          '<p>' + esc(g.notes || 'No context notes provided.') + '</p>' +
          '<div class="tools">' +
            act('editGoal:' + g.id, 'Edit goal', 'link', 'edit') +
            (g.status === 'active' ? act('goalStatus:' + g.id + ':paused', 'Pause goal', 'link') : '') +
            (g.status === 'paused' ? act('goalStatus:' + g.id + ':active', 'Resume goal', 'link') : '') +
            (g.status !== 'closed' ? act('closeGoal:' + g.id, 'Close goal', 'link') : '') +
          '</div>' +
        '</article>';
      }).join('')
    : '<section class="card blank"><div class="avatar v2">' + I('Goals') + '</div><h2>No goals yet.</h2><p>Assign an objective to an external client. Harksome prescribes no steps — the external client decides how to pursue it within its permissions.</p>' +
      (anyEnabled ? act('newGoal:', 'New goal', 'btn pri', 'add') : '') + '</section>';

  return '<div class="group">' + head +
    (!anyEnabled ? '<div class="notice">Enable workspace access on at least one external client before assigning a goal.</div>' : '') +
    body +
    '<p class="meta" style="margin-top:18px">Pausing changes a goal’s status only. To stop all client activity, turn off Workspace access in Connected agents.</p>' +
  '</div>';
}

function outreachAuthorityTab() {
  const out = outreachState();
  if (!out) return '';

  const prospectsOn = Boolean(out.prospects_enabled);
  const autonomyOn = Boolean(out.autonomy_enabled);
  const resendReady = Boolean(out.resend_ready);
  const linkedinAuth = Boolean(out.linkedin_authorized);
  const paused = !prospectsOn || !autonomyOn;
  const liveTestSenders = S.senders.filter(s => s.availability === 'live');
  const hasTestRoute = isLiveTestMode() || (S.simulation?.live_senders ?? 0) > 0 || liveTestSenders.length > 0;

  const grants = outreachGrants();
  const activeGrants = grants.filter(g => g.status === 'active');
  const inactiveCount = grants.length - activeGrants.length;
  const visibleGrants = grantFilter === 'all' ? grants : activeGrants;

  const pendingEditions = outreachEditions().filter(e => e.needs_review);
  const pendingInvites = outreachInvitations().filter(x => x.needs_review);
  const linkedinSenders = S.senders.filter(s => s.channel === 'linkedin');
  const enabledAgents = S.agents.filter(a => a.enabled);

  const postureHeadline = !prospectsOn && !autonomyOn
    ? 'Prospect outreach & autonomy are paused'
    : !prospectsOn
      ? 'Prospect outreach is paused'
      : !autonomyOn
        ? 'Autonomous outreach is paused'
        : 'Outreach authority active';

  const postureBody = !prospectsOn
    ? 'Prospect outreach is OFF. Server switches prevent prospect deliveries until explicitly enabled.'
    : !autonomyOn
      ? 'Autonomous execution is OFF. Every prospect or broadcast action requires explicit owner authorization.'
      : 'Prospect outreach and autonomy switches are on. Server validation still enforces every grant, bound and confirmation.';

  const testRouteNote = prospectsOn
    ? '<div class="outreach-test-route">' +
        I('shield') +
        '<span class="grow"><strong>Live outreach senders:</strong> ' +
          esc(liveTestSenders.length || (S.simulation?.live_senders ?? 0)) +
          ' enabled live sender' + ((liveTestSenders.length || (S.simulation?.live_senders ?? 0)) === 1 ? '' : 's') + '.</span>' +
        act('setTab:1', 'Inspect senders' + I('right'), 'link') +
      '</div>'
    : (hasTestRoute
        ? '<div class="outreach-test-route">' +
            I('shield') +
            '<span class="grow"><strong>Owner test route remains active separately</strong> (' +
              esc(liveTestSenders.length || (S.simulation?.live_senders ?? 0)) +
              ' live test sender' + ((liveTestSenders.length || (S.simulation?.live_senders ?? 0)) === 1 ? '' : 's') +
              ' · restricted to server-approved test recipients).</span>' +
            act('setTab:1', 'Inspect senders' + I('right'), 'link') +
          '</div>'
        : '<div class="outreach-test-route muted">' +
            I('shield') +
            '<span class="grow">Owner test routes remain controlled separately from prospect outreach in Accounts &amp; Unipile.</span>' +
            act('setTab:1', 'Accounts & Unipile' + I('right'), 'link') +
          '</div>');

  const postureBanner = '<section class="outreach-posture ' + (paused ? 'paused' : 'active') + '" aria-label="Outreach posture">' +
    '<div class="plan-top">' +
      '<div class="line">' +
        '<span class="outreach-dot lg" aria-hidden="true">' + I(paused ? 'pause' : 'shield') + '</span>' +
        '<div><h2>' + esc(postureHeadline) + '</h2><p>' + esc(postureBody) + '</p></div>' +
      '</div>' +
      tag(paused ? 'Paused' : 'Active', paused ? 'hold' : '') +
    '</div>' +
    testRouteNote +
  '</section>';

  const statusGrid = '<div class="outreach-grid" role="list" aria-label="Outreach readiness">' +
    '<div class="statusbox" role="listitem">' +
      '<small class="kicker">Prospects</small>' +
      '<div class="line">' + chip(prospectsOn ? 'Enabled' : 'Paused (Off)', prospectsOn ? 'good' : 'stop') + '</div>' +
      '<p>' + (prospectsOn ? 'Prospect outreach switch is on.' : 'No prospect outreach leaves Harksome.') + '</p>' +
    '</div>' +
    '<div class="statusbox" role="listitem">' +
      '<small class="kicker">Autonomy</small>' +
      '<div class="line">' + chip(autonomyOn ? 'Enabled' : 'Paused (Off)', autonomyOn ? 'good' : 'hold') + '</div>' +
      '<p>' + (autonomyOn ? 'Bounded grants may execute.' : 'Explicit owner confirmation required.') + '</p>' +
    '</div>' +
    '<div class="statusbox" role="listitem">' +
      '<small class="kicker">Resend email</small>' +
      '<div class="line">' + chip(resendReady ? 'Ready' : 'Not ready', resendReady ? 'good' : 'hold') + '</div>' +
      '<p>' + (resendReady ? (out.newsletter_broadcasts_enabled ? 'Owner approval required for each edition.' : 'Only the test address can receive newsletters.') : 'Connect Resend to send newsletters.') + '</p>' +
    '</div>' +
    '<div class="statusbox" role="listitem">' +
      '<small class="kicker">LinkedIn</small>' +
      '<div class="line">' + chip(linkedinAuth ? 'Authorized' : 'Not authorized', linkedinAuth ? 'good' : 'hold') + '</div>' +
      '<p>Live LinkedIn requires human approval; invitations remain manual handoff only — never auto-sent.</p>' +
    '</div>' +
  '</div>';

  const grantFilterChooser = inactiveCount > 0
    ? chooser(
        ['Active · ' + activeGrants.length, 'All · ' + grants.length],
        grantFilter === 'all' ? 1 : 0,
        'grantScope'
      )
    : '';

  const grantSenders = S.senders.filter(s => s.channel === 'email' || s.channel === 'linkedin');
  const grantMissing = !S.agents.length
    ? 'Register an external client first'
    : !outreachCampaigns().length
      ? 'Create a campaign first'
      : !outreachAudiences().length
        ? 'Create an audience first'
        : !grantSenders.length
          ? 'Configure an email or LinkedIn sender first'
          : '';

  const grantsHead = '<div class="section"><h2>Outreach grants (' + activeGrants.length + ' active)</h2>' +
    '<div class="tools">' +
      grantFilterChooser +
      act('newGrant', 'New grant', 'btn pri sm', 'add', grantMissing ? 'disabled title="' + esc(grantMissing) + '"' : '') +
    '</div></div>';

  const grantsBody = visibleGrants.length
    ? visibleGrants.map(g => {
        const stCls = g.status === 'active' ? '' : (g.status === 'revoked' ? 'stop' : (g.status === 'paused' ? 'hold' : 'muted'));
        const isRevoked = g.status === 'revoked';
        const isStanding = g.scope === 'standing';
        const metaBits = [
          (isStanding ? 'Anchor campaign: ' : 'Campaign: ') + g.campaign_name + (g.campaign_version !== null ? ' (v' + g.campaign_version + ')' : ''),
          (isStanding ? 'Frozen audience (across campaigns): ' : 'Audience: ') + g.audience_name + (g.audience_version !== null ? ' (v' + g.audience_version + ')' : ''),
          'Sender: ' + g.sender_name + (g.sender_address ? ' (' + g.sender_address + ')' : ''),
          'Max new/day: ' + g.max_new_contacts_per_day,
          g.max_touches !== null ? 'Max touches: ' + g.max_touches : '',
          g.total_budget !== null ? 'Budget: ' + g.total_budget : '',
          g.expires_at ? 'Expires ' + fmtDateTime(g.expires_at) : ''
        ].filter(Boolean);

        return '<article class="card sender-card" data-grant-id="' + esc(g.id) + '" data-grant-scope="' + esc(g.scope) + '">' +
          '<div class="plan-top">' +
            '<div>' +
              '<div class="line" style="flex-wrap:wrap">' +
                (agentById(g.agent_id)
                  ? act('goAgent:' + g.agent_id, '<strong>' + esc(g.agent_name) + '</strong>', 'link')
                  : '<strong>' + esc(g.agent_name) + '</strong>') +
                chip(humanize(g.channel), 'good') +
                chip(isStanding ? 'Standing · Frozen audience' : 'Campaign scope', isStanding ? 'hold' : '') +
                chip(g.campaign_name) +
              '</div>' +
              '<div class="sender-meta">' + metaBits.map(b => '<span>' + esc(b) + '</span>').join('') + '</div>' +
            '</div>' +
            '<div class="tools">' +
              tag(humanize(g.status), stCls) +
              (!isRevoked ? act('editGrant:' + g.id, 'Edit', 'btn sm', 'edit') : '') +
              (!isRevoked ? act('revokeGrant:' + g.id, 'Revoke', 'btn sm red', 'stop') : '') +
            '</div>' +
          '</div>' +
          (g.revoke_reason ? '<div class="notice danger"><strong>Revoked:</strong> ' + esc(g.revoke_reason) + (g.revoked_at ? ' · ' + esc(fmtDateTime(g.revoked_at)) : '') + '</div>' : '') +
          '<details><summary>Grant details</summary>' +
            '<div class="facts compact">' +
              '<div><span class="key">Grant ID</span><span class="mono wrap">' + esc(g.id) + '</span></div>' +
              '<div><span class="key">Scope</span><span>' + (isStanding ? 'Standing (same frozen audience across campaigns)' : 'Campaign (single campaign)') + '</span></div>' +
              (g.version !== null ? '<div><span class="key">Version</span><span>v' + esc(g.version) + '</span></div>' : '') +
              (g.audience_version !== null ? '<div><span class="key">Audience ver</span><span>v' + esc(g.audience_version) + '</span></div>' : '') +
              (g.used_today !== null ? '<div><span class="key">Used today</span><span>' + esc(g.used_today) + ' / ' + esc(g.max_new_contacts_per_day) + '</span></div>' : '') +
              (g.total_used !== null ? '<div><span class="key">Total used</span><span>' + esc(g.total_used) + (g.total_budget !== null ? ' / ' + esc(g.total_budget) : '') + '</span></div>' : '') +
              (g.granted_by ? '<div><span class="key">Granted by</span><span>' + esc(g.granted_by) + '</span></div>' : '') +
              (g.created_at ? '<div><span class="key">Created</span><span>' + esc(fmtDateTime(g.created_at)) + '</span></div>' : '') +
              (g.updated_at ? '<div><span class="key">Updated</span><span>' + esc(fmtDateTime(g.updated_at)) + '</span></div>' : '') +
              (g.revoked_at ? '<div><span class="key">Revoked</span><span>' + esc(fmtDateTime(g.revoked_at)) + (g.revoked_by ? ' · ' + esc(g.revoked_by) : '') + '</span></div>' : '') +
            '</div>' +
          '</details>' +
        '</article>';
      }).join('')
    : '<section class="card blank">' +
        '<div class="avatar v2">' + I('shield') + '</div>' +
        '<h2>' + (grants.length ? 'No active outreach grants.' : 'No outreach grants yet.') + '</h2>' +
        '<p>' + (grants.length
          ? 'All existing grants are inactive or revoked. Switch to All to review history or issue a new grant.'
          : 'Bind one agent, campaign, audience, sender and channel (email or LinkedIn) with explicit touch, daily and total caps.') + '</p>' +
        (grants.length
          ? act('grantScope:1', 'Show all grants (' + grants.length + ')', 'btn')
          : (!grantMissing ? act('newGrant', 'Create first grant', 'btn pri', 'add') : '')) +
      '</section>';

  const handoffsCard = '<section class="card sender-card" style="margin-top:24px">' +
    '<div class="plan-top">' +
      '<div><h3>Pending approvals &amp; LinkedIn handoff</h3>' +
      '<small>Newsletter authorizations and prepared LinkedIn invitation handoffs appear in Inbox. LinkedIn invitations are never auto-sent.</small></div>' +
    '</div>' +
    '<div class="outreach-handoff-rows">' +
      '<div class="row">' +
        '<span class="eventicon">' + I('news') + '</span>' +
        '<span class="grow"><strong>Newsletter authorizations</strong><small>' +
          esc(pendingEditions.length) + ' awaiting owner confirmation · ' + (resendReady ? 'Resend ready' : 'Resend not ready') +
        '</small></span>' +
        (pendingEditions.length
          ? navLink('openInboxItem:outreach_edition:' + pendingEditions[0].id, 'Review in Inbox')
          : chip('None pending', 'muted')) +
      '</div>' +
      '<div class="row">' +
        '<span class="eventicon">' + I('People') + '</span>' +
        '<span class="grow"><strong>LinkedIn invitation handoffs</strong><small>' +
          esc(pendingInvites.length) + ' waiting for manual copy &amp; send · ' + (linkedinAuth ? 'LinkedIn authorized' : 'LinkedIn not authorized') +
        '</small></span>' +
        (pendingInvites.length
          ? navLink('openInboxItem:outreach_invite:' + pendingInvites[0].id, 'Review in Inbox')
          : chip('None pending', 'muted')) +
      '</div>' +
    '</div>' +
  '</section>';

  const accountsDisclosure = '<details class="card outreach-disclosure">' +
    '<summary>Connected clients (' + esc(enabledAgents.length) + '/' + esc(S.agents.length) + ' enabled) &amp; sender accounts (' + esc(S.senders.length) + ')</summary>' +
    '<div class="col2" style="margin-top:14px">' +
      '<div>' +
        '<h3>Connected agents</h3>' +
        (S.agents.length
          ? S.agents.map(a =>
              act('goAgent:' + a.id,
                '<span class="grow"><strong>' + esc(a.name) + '</strong><small>' + esc(modeLabel(a.send_mode, agentHasExplicitAutonomyMode(a) ? agentAutonomyMode(a) : null)) + '</small></span>' +
                tag(a.enabled ? 'Enabled' : 'Disabled', a.enabled ? '' : 'stop') +
                I('right'),
                'fieldlink'
              )
            ).join('')
          : '<p class="muted">No connected agents registered.</p>') +
      '</div>' +
      '<div>' +
        '<h3>Sender accounts' + (linkedinSenders.length ? ' · ' + linkedinSenders.length + ' LinkedIn' : '') + '</h3>' +
        (S.senders.length
          ? S.senders.map(s =>
              act('setTab:1',
                '<span class="grow"><strong>' + esc(s.name) + '</strong><small>' + esc(humanize(s.channel)) + ' · ' + esc(s.address) + '</small></span>' +
                chip(s.availability === 'live' ? (prospectsOn ? 'Live' : 'Live test') : humanize(s.availability), s.availability === 'live' ? 'good' : (s.availability === 'disabled' ? 'stop' : 'hold')) +
                I('right'),
                'fieldlink'
              )
            ).join('')
          : '<p class="muted">No sender accounts configured.</p>') +
      '</div>' +
    '</div>' +
  '</details>';

  return '<div class="group">' +
    postureBanner +
    statusGrid +
    grantsHead +
    grantsBody +
    handoffsCard +
    accountsDisclosure +
    '<p class="meta" style="margin-top:16px">Every grant, authorization and manual LinkedIn record is validated server-side. No secrets are stored or displayed here.</p>' +
  '</div>';
}


const supportTopics = new Map([['support','Product support'], ['starter','One Company · $99/month'], ['agency','Agency · $499/month'], ['privacy','Data request']]);
const helpKey = 'harksome.support-topic';
function rememberSupport() {
  const topic = new URLSearchParams(location.search).get('help');
  if (!supportTopics.has(topic)) return;
  try { localStorage.setItem(helpKey, JSON.stringify([topic,Date.now()])); } catch {}
}
function resumeSupport() {
  let topic = new URLSearchParams(location.search).get('help');
  try {
    const info=JSON.parse(localStorage.getItem(helpKey));
    if (!topic && Array.isArray(info) && Date.now()-info[1] < 900000) topic=info[0];
    localStorage.removeItem(helpKey);
  } catch {}
  if(!supportTopics.has(topic)) return;
  const u=new URL(location.href);
  u.searchParams.delete('help');
  u.searchParams.delete('trial');
  history.replaceState(history.state,'',u.pathname+u.search);
  openSupport(topic);
}
async function openSupport(topic) {
  openDialog('Help & support',
    '<p class="muted">Requests and replies stay here in this workspace. <a class="support-guide" target="_blank" rel="noopener" href="/help">Read the guide</a></p>'+
    '<form id="supportForm"><label>Topic<select name="topic">'+
    [...supportTopics].map(([id,name])=>'<option value="'+id+'"'+(topic===id?' selected':'')+'>'+esc(name)+'</option>').join('')+
    '</select></label><label>How can we help?<textarea required maxlength="1000" name="message" placeholder="Leave out passwords, access tokens and client data."></textarea></label>'+
    '<p id="supportNotice" role="status"></p><button class="btn pri" type="submit">Submit request</button></form>'+
    '<h3>My requests</h3><div id="supportList" aria-live="polite">Loading…</div>');
  const form=$('supportForm'), list=$('supportList'), note=$('supportNotice');
  const workspace=S.workspace_id, loginToken=token;
  const current=()=>form.isConnected && $('pop').open && workspace===S?.workspace_id && token===loginToken;
  let generation=0;
  async function load() {
    const g=++generation;
    try {
      const data=await apiFetch('/api/helpdesk');
      if (g!==generation || !current()) return;
      list.innerHTML=data.items.map(item=>'<article><b>'+esc(supportTopics.get(item.topic))+'</b> · '+esc(fmtDateTime(item.created_at))+
        '<p>'+esc(item.message)+'</p><p>'+esc(item.reply || 'Waiting for a reply')+'</p></article>').join('') || '<p>No requests yet.</p>';
    } catch (err) { if (g===generation && current()) list.textContent=err.message; }
  }
  let previous='', key='';
  form.addEventListener('submit', async e=>{
    e.preventDefault();
    e.stopPropagation();
    const button=form.querySelector('button');
    if (!current() || button.disabled) return;
    const data=new FormData(form);
    const message=String(data.get('message')).replace(/\s+/g,' ').trim();
    if(!message){note.textContent='Please include a message.';return;}
    const choice=String(data.get('topic'));
    const fingerprint=JSON.stringify([choice,message]);
    if (fingerprint!==previous){key=crypto.randomUUID();previous=fingerprint;}
    const fields=[...form.elements];
    fields.forEach(f=>{f.disabled=true;});
    try {
      await apiFetch('/api/helpdesk',{topic:choice,message,request_id:key});
      if(!current()) return;
      previous='';
      form.reset();
      note.textContent='Request saved. Check My requests here for a reply.';
      await load();
    } catch(err){ if(current()) note.textContent=err.message; }
    finally {fields.forEach(f=>{f.disabled=false;});}
  });
  await load();
}
rememberSupport();
// ---------- Dialogs & Forms ----------

function openDialog(titleText, bodyHtml) {
  const box = $('pop');
  if (!box.open) previousFocus = document.activeElement;
  box.innerHTML = '<div class="modal"><div class="line"><h2 id="dt" class="grow">' + esc(titleText) + '</h2>' +
    '<button type="button" class="btn" aria-label="Close" data-do="closeDialog">' + I('x') + '</button></div>' + bodyHtml + '</div>';
  if (!box.open) box.showModal();
  const focusTarget = box.querySelector('input:not([type=hidden]),textarea,select,button[data-do="closeDialog"]');
  focusTarget?.focus();
}

function closeDialog() {
  const box = $('pop');
  if (box.open) box.close();
}

function buildSearchRows(q) {
  const needle = (q || '').trim().toLowerCase();
  const rows = [];
  for (const c of S.contacts) {
    rows.push({ title: c.name, sub: (c.company ? c.company + ' · ' : '') + emailLabel(c), action: 'goContact:' + c.id, icon: avatar(c.name, c.id, 'small') });
  }
  for (const item of inboxItems().filter(x => x.needsReview)) {
    rows.push({ title: item.title + ' — ' + item.subtitle, sub: 'Inbox · Needs review', action: 'openInboxItem:' + item.key, icon: I('Inbox') });
  }
  for (const c of S.campaigns) {
    rows.push({ title: c.name, sub: 'Campaign · ' + humanize(c.status), action: 'goCampaign:' + c.id, icon: I('Campaigns') });
  }
  const outreachEdIds = new Set(outreachEditions().map(e => e.id));

  for (const e of S.editions) {
    if (outreachEdIds.has(e.id)) continue;
    rows.push({ title: e.subject, sub: 'Newsletter · ' + humanize(e.topic), action: 'openInboxItem:edition:' + e.id, icon: I('news') });
  }
  for (const r of S.records) {
    rows.push({ title: r.title, sub: humanize(r.kind) + (r.stage ? ' · ' + r.stage : ''), action: 'goRecord:' + r.id, icon: I('Pipeline') });
  }
  for (const g of S.goals) {
    rows.push({ title: g.title, sub: 'Goal · ' + g.agent + ' · ' + humanize(g.status), action: 'openGoal:' + g.id, icon: I('Goals') });
  }
  for (const a of S.agents) {
    rows.push({ title: a.name, sub: 'External client · ' + (a.enabled ? 'Access enabled' : 'Access disabled'), action: 'goAgent:' + a.id, icon: I('Agents') });
  }
  for (const s of S.senders) {
    rows.push({ title: s.name, sub: humanize(s.provider) + ' ' + humanize(s.channel) + ' · ' + s.address, action: 'goAccounts', icon: I('plug') });
  }
  for (const screen of SCREENS) {
    rows.push({ title: screen, sub: 'Screen', action: 'nav:' + screen, icon: I(screen) });
  }

  const matched = needle
    ? rows.filter(r => (r.title + ' ' + r.sub).toLowerCase().includes(needle))
    : rows.slice(0, 12);

  searchIndex = 0;
  const el = $('searchResults');
  if (!el) return;
  el.innerHTML = matched.length
    ? matched.slice(0, 30).map((r, idx) =>
        act(r.action, r.icon + '<span class="grow"><strong>' + esc(r.title) + '</strong><small>' + esc(r.sub) + '</small></span>' + I('right'),
          'result' + (idx === 0 ? ' kbd-focus' : ''))
      ).join('')
    : '<p class="empty">No matches. Try a person, company, deal, campaign or screen name.</p>';
}

function openWorkspaceDialog() {
  const sim = S.simulation || {};
  const prospectsLive = isProspectOutreachEnabled();
  const liveMode = isLiveTestMode();
  const out = outreachState();
  const modeTag = prospectsLive
    ? tag('Live outreach enabled', '')
    : (liveMode
        ? tag(
            isRestrictedLiveMode()
              ? (sim.external_delivery ? 'Restricted live test (active)' : 'Restricted live test (no live sender enabled)')
              : 'Live test mode',
            sim.external_delivery ? '' : 'hold'
          )
        : tag('Simulation only', 'hold'));
  openDialog(prospectsLive ? 'Workspace & live outreach' : (liveMode ? 'Workspace & live test mode' : 'Workspace & simulation'),
    '<div class="facts">' +
      '<div><span class="key">Workspace</span><strong>' + esc(S.workspace) + '</strong></div>' +
      '<div><span class="key">Workspace ID</span><span class="mono wrap">' + esc(S.workspace_id) + '</span></div>' +
      '<div><span class="key">Signed in as</span><span>' + esc(S.actor) + '</span></div>' +
      '<div><span class="key">Outreach mode</span>' + modeTag + '</div>' +
      (out
        ? '<div><span class="key">Prospects</span>' + chip(out.prospects_enabled ? 'Enabled' : 'Paused (Off)', out.prospects_enabled ? 'good' : 'stop') + '</div>' +
          '<div><span class="key">Autonomy</span>' + chip(out.autonomy_enabled ? 'Enabled' : 'Paused (Off)', out.autonomy_enabled ? 'good' : 'hold') + '</div>' +
          '<div><span class="key">Resend / LinkedIn</span><span>' + (out.resend_ready ? 'Resend ready' : 'Resend not ready') + ' · ' + (out.linkedin_authorized ? 'LinkedIn authorized' : 'LinkedIn not authorized') + '</span></div>'
        : '') +
      (isUnipileV2() ? '<div><span class="key">Unipile API</span><span>V2 enabled</span></div>' : '') +
      '<div><span class="key">Live senders</span><span>' + esc(sim.live_senders ?? 0) + '</span></div>' +
      '<div><span class="key">Reply ingestion</span><span>' + esc(humanize(sim.reply_ingestion || 'not_connected')) + '</span></div>' +
      '<div><span class="key">Delivery worker</span><span>' + esc(humanize(sim.worker_dispatch || 'not_connected')) + '</span></div>' +
    '</div>' +
    (prospectsLive
      ? '<div class="notice info"><strong>Live prospect outreach is enabled.</strong> Authorized campaigns, grants and verified senders can deliver externally within server-validated limits.</div>' +
        '<p>Connected agents connect over MCP and choose strategy within your permissions. Harksome hosts no models.</p>'
      : (liveMode
          ? '<div class="notice info"><strong>Restricted live TEST scope:</strong> Unipile V2 live delivery for LinkedIn and email is restricted to explicitly authorized routes and server-approved test recipients only. Other recipients are blocked on live senders.</div>' +
            '<p>Connected agents connect over MCP and choose strategy within your permissions. Harksome hosts no models.</p>'
          : '<p>Connected agents connect over MCP and choose strategy within your permissions. Harksome hosts no models and keeps real outreach off in simulation mode.</p>')) +
    act('nav:Settings', I('Settings') + '<span class="grow"><strong>Settings &amp; connected agents</strong><small>Permissions, grants and Unipile accounts</small></span>' + I('right'), 'result') +
    act('refreshNow', I('refresh') + '<span class="grow"><strong>Refresh workspace</strong><small>Fetch latest state from PostgreSQL</small></span>' + I('right'), 'result') +
    act('signOut', I('exit') + '<span class="grow"><strong>Sign out</strong><small>End this session</small></span>' + I('right'), 'result')
  );
}

function openRevisionDialog(kind, id, version, agentName, targetLabel) {
  openDialog('Ask ' + (agentName || 'client') + ' for changes',
    '<form id="revisionForm" data-kind="' + esc(kind) + '" data-id="' + esc(id) + '" data-version="' + esc(version || '') + '">' +
      '<p>Target: <strong>' + esc(targetLabel) + '</strong></p>' +
      '<label>What should ' + esc(agentName || 'the client') + ' revise?' +
        '<textarea name="feedback" rows="4" required maxlength="2000" placeholder="For example: keep it under 80 words and avoid quoting prices."></textarea>' +
      '</label>' +
      '<p>This closes the current request and records your feedback in workspace events so connected MCP clients see it immediately.</p>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Request changes</button></div>' +
    '</form>'
  );
}

function openPolicyConfirm(change) {
  const ag = agentById(selectedAgentId);
  if (!ag) return;
  const wasBlocked = ag.send_mode === 'deny';
  const prevMode = agentAutonomyMode(ag);

  if (change.kind === 'autonomy_mode') {
    const target = normalizeAutonomyMode(change.value, 'review');
    if (!wasBlocked && prevMode === target && ag.send_mode === sendModeForAutonomy(target)) {
      return;
    }
  }
  if (change.kind === 'block_messaging' && wasBlocked === Boolean(change.value)) {
    return;
  }

  const next = buildAgentSetPayload(ag, change);
  const nextBlocked = next.send_mode === 'deny';
  const nextMode = next.autonomy_mode ? normalizeAutonomyMode(next.autonomy_mode, next.send_mode) : prevMode;
  const out = outreachState();

  const affectedActions = S.actions.filter(a =>
    a.actor_id === ag.id && a.status === 'pending' &&
    (!next.enabled || next.send_mode !== 'review' || (change.field === 'can_publish' && !next.can_publish && a.edition_id))
  ).length;
  const affectedPlans = S.plans.filter(p =>
    p.actor_id === ag.id && p.approval === 'approved' && (!next.enabled || next.send_mode === 'deny')
  ).length;

  const warnings = [];
  if (affectedActions) warnings.push('Cancel ' + affectedActions + ' pending message request' + (affectedActions === 1 ? '' : 's') + '.');
  if (affectedPlans) warnings.push('Invalidate ' + affectedPlans + ' approved outreach plan' + (affectedPlans === 1 ? '' : 's') + '.');
  if (ag.send_mode === 'allow' && (!next.enabled || next.send_mode !== 'allow')) {
    warnings.push('Live grant-backed plan approvals for ' + ag.name + ' will be invalidated and will not revive automatically.');
  } else if (!wasBlocked && prevMode === 'autonomous' && next.send_mode === 'allow' && nextMode === 'campaign') {
    warnings.push('Standing grants require Autonomous mode; standing-grant-backed authority will no longer apply in Campaign mode.');
  }

  let title = 'Change ' + ag.name + ' permissions?';
  let detail = '';
  let ctaLabel = 'Apply change';
  let ctaCls = 'btn pri';
  let toastText = 'Client permissions updated.';

  if (change.kind === 'autonomy_mode') {
    const label = autonomyModeLabel(nextMode);
    title = wasBlocked
      ? 'Unblock ' + ag.name + ' into ' + label + ' mode?'
      : 'Switch ' + ag.name + ' to ' + label + ' mode?';
    detail = wasBlocked
      ? 'This removes the independent messaging block (send_mode: ' + next.send_mode + ') and sets autonomy mode to ' + label + '.'
      : 'Outreach autonomy will change from ' + autonomyModeLabel(prevMode) + ' to ' + label + ' (send_mode: ' + next.send_mode + ').';
    ctaLabel = wasBlocked ? 'Unblock & set ' + label : 'Set ' + label + ' mode';
    toastText = ag.name + ' set to ' + label + ' mode.';
  } else if (change.kind === 'block_messaging') {
    if (nextBlocked) {
      title = 'Block all messaging for ' + ag.name + '?';
      detail = 'Messaging will be independently blocked (send_mode: deny). ' + ag.name + ' will not be able to request emails, newsletters or grant-backed outreach.';
      ctaLabel = 'Block messaging';
      ctaCls = 'btn red pri-danger';
      toastText = ag.name + ' messaging blocked.';
    } else {
      const label = autonomyModeLabel(nextMode);
      title = 'Unblock messaging for ' + ag.name + '?';
      detail = 'Messaging will resume in ' + label + ' mode (send_mode: ' + next.send_mode + ').';
      ctaLabel = 'Unblock into ' + label;
      toastText = ag.name + ' messaging unblocked (' + label + ' mode).';
    }
  } else {
    const labels = { enabled: 'Workspace access', can_write: 'Record changes', can_publish: 'Newsletters' };
    detail = labels[change.field] + ' will be turned ' + (change.value ? 'on.' : 'off.');
  }

  const deliveryNotices = [];
  if (!isLiveTestMode()) {
    deliveryNotices.push('<div class="notice"><strong>External delivery is disabled (simulation mode).</strong> Applying this change updates policy only — no live outreach leaves this workspace.</div>');
  } else if (isRestrictedLiveMode()) {
    deliveryNotices.push('<div class="notice info"><strong>Restricted live test mode:</strong> Live LinkedIn and email delivery only runs on explicitly authorized routes to approved test recipients; the server blocks other live routes.</div>');
  } else if (out && !out.prospects_enabled) {
    deliveryNotices.push('<div class="notice"><strong>Prospect delivery is paused on the server.</strong> Changing this setting does not enable prospect outreach.</div>');
  } else if (isProspectOutreachEnabled() && (S.simulation?.live_senders ?? 0) === 0) {
    deliveryNotices.push('<div class="notice"><strong>No live sender is enabled.</strong> Configure and enable a sender in Accounts &amp; Unipile before external delivery can run.</div>');
  }

  if (out && !out.autonomy_enabled && next.send_mode === 'allow') {
    deliveryNotices.push('<div class="notice"><strong>Server autonomous outreach is off.</strong> Delegated grants will not auto-authorize plans until enabled on the server.</div>');
  }

  const linkedinConfirmNote = next.send_mode === 'allow'
    ? '<p><strong>Human LinkedIn approval:</strong> LinkedIn invitations always remain manual handoff in LinkedIn, and live LinkedIn sends still require individual owner approval.</p>'
    : '';

  pendingPolicy = { payload: next, toastText };
  openDialog(title,
    '<p>' + esc(detail) + (warnings.length ? '\n\n' + esc(warnings.join(' ')) : '') + '</p>' +
    deliveryNotices.join('') +
    linkedinConfirmNote +
    '<div class="error" role="alert" id="formError"></div>' +
    '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + act('applyPolicy', ctaLabel, ctaCls) + '</div>'
  );
}

function emailMissing(c) {
  return /@no-email\.invalid$/i.test(c?.email || '');
}
function emailLabel(c) {
  return emailMissing(c) ? 'No email on file' : c.email;
}

function openContactForm(c = null) {
  openDialog(c ? 'Edit person' : 'Add person',
    '<form id="contactForm" data-id="' + esc(c?.id || '') + '" data-version="' + esc(c?.version || '') + '">' +
      '<label>Name<input name="name" required maxlength="200" value="' + esc(c?.name || '') + '"></label>' +
      '<label>Email<input name="email" type="email" ' + (emailMissing(c) ? 'placeholder="No email on file"' : 'required') + ' maxlength="320" value="' + esc(emailMissing(c) ? '' : c?.email || '') + '"></label>' +
      '<label>Company<input name="company" maxlength="200" value="' + esc(c?.company || '') + '"></label>' +
      '<label>Notes<textarea name="notes" rows="4" maxlength="10000">' + esc(c?.notes || '') + '</textarea></label>' +
      (c ? '<label class="check"><input type="checkbox" name="suppressed" ' + (c.suppressed ? 'checked' : '') + '>Do not contact (suppress all outreach)</label>' : '') +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">' + (c ? 'Save changes' : 'Add person') + '</button></div>' +
    '</form>'
  );
}

function openAddressForm(c) {
  const existing = c.addresses || {};
  openDialog('Set channel address',
    '<form id="addressForm" data-id="' + esc(c.id) + '" data-version="' + esc(c.version) + '">' +
      '<p>Set a non-email endpoint for <strong>' + esc(c.name) + '</strong>. Changing an address advances the contact version and cancels pending approvals.</p>' +
      '<label>Channel<select name="channel">' +
        ['linkedin', 'whatsapp', 'sms'].map(ch => '<option value="' + ch + '">' + humanize(ch) + (existing[ch] ? ' (current: ' + esc(existing[ch]) + ')' : '') + '</option>').join('') +
      '</select></label>' +
      '<label>Address or handle<input name="address" required maxlength="320" placeholder="e.g. fictional-handle or +15550100"></label>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Save address</button></div>' +
    '</form>'
  );
}

function openConsentForm(c) {
  const knownTopics = [...new Set([
    ...(c.subscriptions || []).map(s => s.topic),
    ...S.editions.map(e => e.topic)
  ])].sort();
  openDialog('Manage consent',
    '<form id="consentForm" data-id="' + esc(c.id) + '">' +
      '<p>' + esc(c.name) + ' · ' + esc(emailLabel(c)) + '</p>' +
      '<label>Topic<input name="topic" required maxlength="80" list="knownTopics" placeholder="e.g. product notes"></label>' +
      '<datalist id="knownTopics">' + knownTopics.map(t => '<option value="' + esc(t) + '"></option>').join('') + '</datalist>' +
      '<label>Action<select name="action"><option value="subscribe">Record opt-in</option><option value="unsubscribe">Unsubscribe</option></select></label>' +
      '<label>Consent evidence<textarea name="evidence" rows="3" maxlength="500" required placeholder="Where and when did this person opt in?"></textarea></label>' +
      '<p>Opt-in requires evidence. Contact suppression always takes precedence over topic opt-ins.</p>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Save consent</button></div>' +
    '</form>'
  );
  const f = $('consentForm');
  const activeTopics = new Set(c.topics || []);
  f.elements.action.onchange = () => {
    const req = f.elements.action.value === 'subscribe';
    f.elements.evidence.required = req;
    f.elements.evidence.placeholder = req ? 'Where and when did this person opt in?' : 'Optional reason for unsubscribing';
  };
  f.elements.topic.oninput = () => {
    f.elements.action.value = activeTopics.has(f.elements.topic.value.trim().toLowerCase()) ? 'unsubscribe' : 'subscribe';
    f.elements.action.onchange();
  };
}

function openReplyForm(c) {
  openDialog('Record test reply',
    '<form id="replyForm" data-id="' + esc(c.id) + '">' +
      '<p>Simulate an incoming message from <strong>' + esc(c.name) + '</strong>. It appears in Inbox context, Activity and MCP <code>reply_list</code>, and cancels any stale pending drafts.</p>' +
      '<label>Message<textarea name="body" rows="4" required maxlength="10000" placeholder="Enter the simulated customer reply"></textarea></label>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Record reply</button></div>' +
    '</form>'
  );
}

function openMemoryForm(c) {
  openDialog('Record relationship note',
    '<form id="memoryForm" data-id="' + esc(c.id) + '">' +
      '<p>Append a sourced observation to <strong>' + esc(c.name) + '</strong>’s timeline.</p>' +
      '<label>Category<input name="category" required maxlength="80" value="observation" placeholder="observation, preference, decision"></label>' +
      '<label>Observation<textarea name="text" rows="4" required maxlength="5000" placeholder="What happened or what did they ask for?"></textarea></label>' +
      '<label>Source<input name="source" required maxlength="500" value="Owner note" placeholder="Call notes, email, meeting"></label>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Save note</button></div>' +
    '</form>'
  );
}

function openAudienceForm(u = null) {
  const chosen = new Set(u?.contact_ids || []);
  const unloadedCount = (u?.contact_ids || []).filter(id => !loadedContactById(id)).length;
  const peopleChecks = sortedContacts('').map(c =>
    '<label class="check"><input type="checkbox" name="contacts" value="' + esc(c.id) + '" ' + (chosen.has(c.id) ? 'checked' : '') + '>' +
    esc(c.name) + ' · ' + esc(emailLabel(c)) + (c.suppressed ? ' (suppressed)' : '') + '</label>'
  ).join('');
  openDialog(u ? 'Edit audience' : 'New audience',
    '<form id="audienceForm" data-id="' + esc(u?.id || '') + '" data-version="' + esc(u?.version || '') + '">' +
      '<label>Audience name<input name="name" required maxlength="200" value="' + esc(u?.name || '') + '" placeholder="e.g. Spring pilot accounts"></label>' +
      '<label>Members (' + S.contacts.length + ' loaded)<div class="pick">' + (peopleChecks || '<span class="muted">No contacts available yet.</span>') + '</div></label>' +
      (unloadedCount > 0 ? '<p>' + esc(unloadedCount) + ' linked member' + (unloadedCount === 1 ? '' : 's') + ' outside the loaded 500 contacts will be preserved automatically.</p>' : '') +
      (u ? '<p>Removing a contact from an audience invalidates approval on their active plan.</p>' : '') +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">' + (u ? 'Save audience' : 'Create audience') + '</button></div>' +
    '</form>'
  );
}

function openCampaignForm(camp = null) {
  if (!camp && !S.audiences.length) {
    openAudienceForm(null);
    notify('Create an audience first, then attach a campaign to it.');
    return;
  }
  const audOpts = S.audiences.map(u => '<option value="' + esc(u.id) + '">' + esc(u.name) + ' (' + u.contact_ids.length + ')</option>').join('');
  openDialog(camp ? 'Edit campaign' : 'New campaign',
    '<form id="campaignForm" data-id="' + esc(camp?.id || '') + '" data-version="' + esc(camp?.version || '') + '">' +
      '<label>Campaign name<input name="name" required maxlength="200" value="' + esc(camp?.name || '') + '" placeholder="e.g. Q2 onboarding check-ins"></label>' +
      (!camp ? '<label>Audience<select name="audience_id" required>' + audOpts + '</select></label>' : '') +
      '<label>Brief<textarea name="brief" rows="4" maxlength="10000" placeholder="Context, boundaries and goals for connected agents proposing individual plans.">' + esc(camp?.brief || '') + '</textarea></label>' +
      (!camp ? '<label>Initial status<select name="status"><option value="draft">Draft</option><option value="active">Active</option></select></label>' : '') +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">' + (camp ? 'Save changes' : 'Create campaign') + '</button></div>' +
    '</form>'
  );
}

function openRecordForm(rec = null, defaultKind = 'deal', defaultParentId = '') {
  const kind = rec?.kind || defaultKind || 'deal';
  const parentId = rec ? (rec.parent_id || '') : defaultParentId;
  const loadedParents = S.records.filter(x => x.id !== rec?.id);
  const existingParentLabel = rec?.parent_title
    ? rec.parent_title + (rec.parent_kind ? ' (' + humanize(rec.parent_kind) + ')' : '') + ' — outside loaded 200'
    : 'Linked record (' + parentId + ') — outside loaded 200';
  const existingParentOpt = parentId && !loadedParents.some(x => x.id === parentId)
    ? '<option value="' + esc(parentId) + '" selected>' + esc(existingParentLabel) + '</option>'
    : '';
  const parentOpts = loadedParents.map(x =>
    '<option value="' + esc(x.id) + '" ' + (x.id === parentId ? 'selected' : '') + '>' + esc(x.title) + ' (' + humanize(x.kind) + ')</option>'
  ).join('');
  const prior = new Set(rec?.contact_ids || []);
  const unloadedContacts = (rec?.contact_ids || []).filter(id => !loadedContactById(id));
  const contactChecks = sortedContacts('').map(c =>
    '<label class="check"><input type="checkbox" name="contacts" value="' + esc(c.id) + '" ' + (prior.has(c.id) ? 'checked' : '') + '>' +
    esc(c.name) + ' · ' + esc(emailLabel(c)) + '</label>'
  ).join('');

  openDialog(rec ? 'Edit ' + humanize(rec.kind).toLowerCase() : 'New ' + humanize(kind).toLowerCase(),
    '<form id="recordForm" data-id="' + esc(rec?.id || '') + '" data-version="' + esc(rec?.version || '') + '">' +
      (!rec ? '<label>Type<select name="kind">' + RECORD_KINDS.map(([k, , s]) => '<option value="' + k + '" ' + (k === kind ? 'selected' : '') + '>' + s + '</option>').join('') + '</select></label>' : '') +
      '<label>Title<input name="title" required maxlength="250" value="' + esc(rec?.title || '') + '" placeholder="e.g. Juniper Works onboarding"></label>' +
      '<label>Stage<input name="stage" maxlength="120" value="' + esc(rec?.stage || '') + '" placeholder="Freeform stage, e.g. In discussion"></label>' +
      '<label>Parent record (e.g. Company or Deal)<select name="parent_id"><option value="">None</option>' + existingParentOpt + parentOpts + '</select></label>' +
      '<label>Connected people<div class="pick">' + (contactChecks || '<span class="muted">No contacts yet.</span>') + '</div></label>' +
      (unloadedContacts.length > 0 ? '<p>' + esc(unloadedContacts.length) + ' linked contact' + (unloadedContacts.length === 1 ? '' : 's') + ' outside the loaded 500 will be preserved automatically.</p>' : '') +
      '<label>Notes<textarea name="notes" rows="3" maxlength="10000">' + esc(rec?.notes || '') + '</textarea></label>' +
      '<label>Properties (JSON object)<textarea name="properties" rows="3" class="mono" spellcheck="false">' + esc(JSON.stringify(rec?.properties || {}, null, 2)) + '</textarea></label>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">' + (rec ? 'Save changes' : 'Create record') + '</button></div>' +
    '</form>'
  );
}

function openSenderForm(s = null) {
  const provider = s?.provider || 'simulation';
  const channel = s?.channel || 'email';
  const enabled = s ? s.enabled : (provider === 'simulation');
  const prospectsLive = isProspectOutreachEnabled();
  const liveMode = isLiveTestMode();
  const canToggleUnipile = Boolean(s && s.provider === 'unipile' && (s.enabled || unipileCanEnable(s)));
  const lockUnipile = provider === 'unipile' && !canToggleUnipile;
  const unipileOptionLabel = prospectsLive
    ? 'Unipile (sign in via Hosted Auth before enabling for live delivery)'
    : (liveMode
        ? 'Unipile (sign in via Hosted Auth before enabling for restricted live test)'
        : 'Unipile (disabled until live delivery is enabled)');

  openDialog(s ? 'Edit sender account' : 'Add sender account',
    '<form id="senderForm" data-id="' + esc(s?.id || '') + '" data-version="' + esc(s?.version || '') + '">' +
      '<label>Account name<input name="name" required maxlength="200" value="' + esc(s?.name || '') + '" placeholder="e.g. Founders desk or Unipile LinkedIn"></label>' +
      (!s ? '<label>Channel<select name="channel">' + ['email', 'linkedin', 'whatsapp', 'sms'].map(ch => '<option value="' + ch + '" ' + (ch === channel ? 'selected' : '') + '>' + humanize(ch) + '</option>').join('') + '</select></label>' : '<p>Channel: <strong>' + esc(humanize(s.channel)) + '</strong> (fixed per sender).</p>') +
      '<label>Provider<select name="provider" id="senderProvider">' +
        '<option value="simulation" ' + (provider === 'simulation' ? 'selected' : '') + '>Simulation (local only)</option>' +
        '<option value="unipile" ' + (provider === 'unipile' ? 'selected' : '') + '>' + esc(unipileOptionLabel) + '</option>' +
      '</select></label>' +
      '<label>Sender address or account handle<input name="address" required maxlength="320" value="' + esc(s?.address || '') + '" placeholder="desk@example.invalid or fictional-handle"></label>' +
      '<label>Daily send limit (0–1000 attempts per 24h)<input name="daily_limit" type="number" min="0" max="1000" step="1" required value="' + esc(s?.daily_limit ?? 50) + '"></label>' +
      '<label>Server credential alias (optional, never paste secrets)<input name="credential_ref" maxlength="104" class="mono" value="' + esc(s?.credential_ref || '') + '" placeholder="env:UNIPILE_&lt;ALIAS&gt;"></label>' +
      '<label class="check"><input type="checkbox" name="enabled" id="senderEnabled" ' + (enabled ? 'checked' : '') + ' ' + (lockUnipile ? 'disabled' : '') + '>Enable this sender</label>' +
      '<p id="senderHint"></p>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">' + (s ? 'Save account' : 'Add account') + '</button></div>' +
    '</form>'
  );
  const f = $('senderForm');
  const provEl = $('senderProvider');
  const chanEl = f.elements.channel || null;
  const enEl = $('senderEnabled');
  const hintEl = $('senderHint');
  const addrEl = f.elements.address;
  const credEl = f.elements.credential_ref;
  const readiness = s ? unipileViewForSender(s).readiness : null;
  const blockers = Array.isArray(readiness?.blockers) ? readiness.blockers : [];

  function syncSenderEnableControl() {
    const isLive = provEl.value === 'unipile';
    if (!isLive) {
      enEl.disabled = false;
      hintEl.textContent = 'Changing name or daily limit keeps plan approvals. Changing address, provider, credential ref or enabled state invalidates approved plans.';
      return;
    }
    const ch = chanEl ? chanEl.value : (s?.channel || 'email');
    const addrVal = addrEl.value.trim();
    const credVal = credEl.value.trim();
    const identityChanged = Boolean(s) && (addrVal !== (s.address || '') || (credVal && credVal !== (s.credential_ref || '')));
    if (!s) {
      enEl.checked = false;
      enEl.disabled = true;
      if (!['email', 'linkedin'].includes(ch)) {
        hintEl.textContent = 'Unipile Hosted Auth and live delivery support email and linkedin channels only.';
      } else {
        hintEl.textContent = prospectsLive
          ? 'Save this Unipile sender disabled first, then verify account identity before enabling live delivery.'
          : (liveMode
              ? 'Save this Unipile sender disabled first, then select Import existing to verify account identity before enabling restricted live test delivery (approved LinkedIn/email test recipients only).'
              : 'Live providers stay disabled in this simulation release. Real outreach is OFF.');
      }
      return;
    }
    if (s.provider !== 'unipile') {
      enEl.checked = false;
      enEl.disabled = true;
      hintEl.textContent = 'Save while disabled first, then sign in via Hosted Auth and verify account readiness before enabling.';
      return;
    }
    if (s.enabled) {
      enEl.disabled = false;
      hintEl.textContent = identityChanged
        ? 'Changing address or credential ref requires disabling this sender first and re-verifying via Hosted Auth.'
        : (prospectsLive
            ? 'Enabled for live delivery. Uncheck to disable; changing enabled state invalidates approved plans.'
            : 'Enabled for restricted live test delivery (approved LinkedIn and email test recipients only). Uncheck to disable; changing enabled state invalidates approved plans.');
      return;
    }
    if (unipileCanEnable(s) && !identityChanged) {
      enEl.disabled = false;
      hintEl.textContent = prospectsLive
        ? 'Account is verified and ready. Check to enable live delivery (keeps sender identity intact).'
        : 'Account is verified and ready. Check to enable restricted live test delivery (approved LinkedIn and email test recipients only; keeps sender identity intact).';
      return;
    }
    enEl.checked = false;
    enEl.disabled = true;
    if (unipileCanEnable(s) && identityChanged) {
      hintEl.textContent = 'Save identity or credential changes while disabled first, then verify Unipile Hosted Auth readiness before enabling.';
    } else if (!readiness || blockers.includes('live_providers_disabled')) {
      hintEl.textContent = liveMode
        ? 'Live outreach is disabled for this sender (live_providers_disabled).'
        : 'Live providers stay disabled in this simulation release. Real outreach is OFF.';
    } else if (!readiness.credentials_configured) {
      hintEl.textContent = prospectsLive
        ? 'Allowlist this env:UNIPILE_<ALIAS> for this workspace on the server before enabling live delivery.'
        : 'Allowlist this env:UNIPILE_<ALIAS> for this workspace on the server before enabling restricted live test delivery.';
    } else {
      hintEl.textContent = prospectsLive
        ? 'Sign in and verify this Unipile account via Hosted Auth until Account ready is green before enabling live delivery.'
        : 'Sign in and verify this Unipile account via Hosted Auth until Account ready is green before enabling restricted live test delivery.';
    }
  }

  provEl.onchange = syncSenderEnableControl;
  if (chanEl) chanEl.onchange = syncSenderEnableControl;
  addrEl.oninput = syncSenderEnableControl;
  credEl.oninput = syncSenderEnableControl;
  syncSenderEnableControl();
}

function openUnipileToggleModal(s, nextEnabled) {
  const { account } = unipileViewForSender(s);
  const prospectsLive = isProspectOutreachEnabled();
  if (nextEnabled && !unipileCanEnable(s)) {
    notify('This Unipile sender is not ready to enable.', true);
    return;
  }
  openDialog(nextEnabled ? (prospectsLive ? 'Enable Unipile sender for live delivery?' : 'Enable Unipile sender for live test?') : 'Disable Unipile sender?',
    '<div class="facts">' +
      '<div><span class="key">Sender</span><strong>' + esc(s.name) + '</strong></div>' +
      '<div><span class="key">Channel</span><span>' + esc(humanize(s.channel)) + '</span></div>' +
      '<div><span class="key">Verified address</span><span class="mono">' + esc(s.address) + '</span></div>' +
      '<div><span class="key">Env ref</span><span class="mono">' + esc(s.credential_ref || 'Not set') + '</span></div>' +
      (account?.provider_account_id ? '<div><span class="key">Bound account</span><span class="mono">' + esc(account.provider_account_id) + '</span></div>' : '') +
    '</div>' +
    (nextEnabled
      ? (prospectsLive
          ? '<div class="notice info"><strong>Live delivery:</strong> Enabling this verified ' + esc(humanize(s.channel)) + ' sender allows live Unipile V2 delivery governed by server grants and workspace policy.</div>'
          : '<div class="notice info"><strong>Restricted live TEST delivery:</strong> Enabling this verified ' + esc(humanize(s.channel)) + ' sender allows live Unipile V2 delivery to server-approved test recipients only. Harksome blocks other recipients on this sender. Actual approved recipient data is never shown here.</div>') +
        '<p>This sends an explicit <span class="mono">sender_save</span> update (<span class="mono">enabled: true</span>) while keeping sender identity unchanged. Changing enabled state invalidates any previously approved plans using this sender.</p>'
      : '<div class="notice">Disabling this sender stops live delivery through it and invalidates any previously approved plans referencing this sender.</div>' +
        '<p>This sends an explicit <span class="mono">sender_save</span> update (<span class="mono">enabled: false</span>) while keeping sender identity unchanged.</p>') +
    '<div class="error" role="alert" id="formError"></div>' +
    '<div class="ft">' +
      act('closeDialog', 'Cancel', 'btn') +
      act('confirmUnipileToggle:' + s.id + ':' + s.version + ':' + nextEnabled, nextEnabled ? (prospectsLive ? 'Enable for live delivery' : 'Enable for live test') : 'Disable sender', 'btn pri', nextEnabled ? 'check' : 'pause') +
    '</div>'
  );
}

function openDeliveryResolveDialog(deliveryId, outcome) {
  const issue = issueByDeliveryId(deliveryId) || findUnresolvedTouchByDeliveryId(deliveryId);
  if (!issue) return;
  const touchSender = (() => {
    for (const p of (S?.plans || [])) {
      const t = (p.touches || []).find(x => x.delivery_id === deliveryId);
      if (t) return senderById(t.sender_id);
    }
    return null;
  })();
  const isLiveTouch = Boolean(touchSender?.provider === 'unipile' && isLiveTestMode());
  const meta = {
    retry: {
      title: 'Authorize delivery retry?',
      cta: 'Authorize retry',
      body: !isLiveTestMode()
        ? 'You are authorizing Harksome to attempt delivery again. For an unknown delivery, the worker checks with the provider before resending. Simulation only while live outreach is off.'
        : (isLiveTouch
            ? (isProspectOutreachEnabled()
                ? 'You are authorizing Harksome to attempt live delivery again via Unipile. For an unknown delivery, the worker checks with the provider before resending.'
                : 'You are authorizing Harksome to attempt live delivery again via Unipile. For an unknown delivery, the worker checks with the provider before resending. Live LinkedIn and email delivery are restricted to approved test recipients only.')
            : 'You are authorizing Harksome to attempt delivery again on this simulation sender. For an unknown delivery, the worker checks with the provider before resending.')
    },
    delivered: {
      title: 'Confirm message arrived?',
      cta: 'Confirm arrived',
      body: isLiveTouch
        ? 'You are confirming this live message already arrived. Harksome will record it as delivered without resending and unblock any waiting follow-up touches.'
        : 'You are confirming this message already arrived. Harksome will mark it as delivered (simulated) without resending and unblock any waiting follow-up touches.'
    },
    not_delivered: {
      title: issue.state === 'unknown' ? 'Skip unconfirmed delivery?' : 'Skip failed delivery?',
      cta: 'Skip message',
      body: 'You are marking this touch as not delivered and skipping it. No retry will occur, and any waiting follow-up touches in this plan can proceed.'
    }
  }[outcome];
  if (!meta) return;

  openDialog(meta.title,
    '<div class="facts">' +
      '<div><span class="key">Recipient</span><strong>' + esc(issue.contact) + ' · ' + esc(issue.recipient) + '</strong></div>' +
      '<div><span class="key">Message</span><span>' + esc(issue.subject || humanize(issue.channel) + ' touch') + '</span></div>' +
      '<div><span class="key">Current state</span>' + tag(issue.state === 'unknown' ? 'Unknown outcome' : 'Delivery failed', 'stop') + '</div>' +
      '<div><span class="key">Reason</span><span>' + esc(humanize(issue.reason || issue.state)) + '</span></div>' +
      (issue.later_touches ? '<div><span class="key">Waiting touches</span><span>' + esc(issue.later_touches) + ' later touch' + (issue.later_touches === 1 ? '' : 'es') + '</span></div>' : '') +
    '</div>' +
    '<p>' + esc(meta.body) + '</p>' +
    '<div class="error" role="alert" id="formError"></div>' +
    '<div class="ft">' +
      act('closeDialog', 'Cancel', 'btn') +
      act('confirmDeliveryResolve:' + deliveryId + ':' + outcome, meta.cta, 'btn pri', outcome === 'not_delivered' ? 'x' : 'check') +
    '</div>'
  );
}

function openUnipileConnectModal(s) {
  const isEmail = s.channel === 'email';
  const { readiness } = unipileViewForSender(s);
  const blockers = Array.isArray(readiness?.blockers) ? readiness.blockers : [];
  const liveLocked = !isLiveTestMode() && (!readiness || blockers.includes('live_providers_disabled'));
  openDialog('Connect Unipile account',
    '<form id="unipileConnectForm" data-id="' + esc(s.id) + '">' +
      '<div class="facts">' +
        '<div><span class="key">Sender</span><strong>' + esc(s.name) + '</strong></div>' +
        '<div><span class="key">Channel</span><span>' + esc(humanize(s.channel)) + '</span></div>' +
        '<div><span class="key">Address</span><span class="mono">' + esc(s.address) + '</span></div>' +
        '<div><span class="key">Env ref</span><span class="mono">' + esc(s.credential_ref || 'Not set') + '</span></div>' +
      '</div>' +
      '<p>Starts a single-use Unipile Hosted Auth session using workspace-allowlisted server aliases and server-configured callback URLs. Completion happens automatically via the authenticated Hosted Auth callback after verifying the account matches <span class="mono">' + esc(s.address) + '</span>. Never enter passwords, cookies or API keys in Harksome.</p>' +
      (isEmail
        ? '<label>Hosted Auth provider<select name="provider_choice">' +
            '<option value="GOOGLE,OUTLOOK,MAIL">All email providers (Google, Outlook, IMAP)</option>' +
            '<option value="GOOGLE">Google / Gmail only</option>' +
            '<option value="OUTLOOK">Outlook / Microsoft only</option>' +
            '<option value="MAIL">IMAP / Mail only</option>' +
          '</select></label>'
        : '<p>Provider: <strong>LinkedIn</strong> (fixed for LinkedIn senders).</p>') +
      '<label>Session expiry<select name="ttl_minutes">' +
        '<option value="15">15 minutes</option>' +
        '<option value="30" selected>30 minutes</option>' +
        '<option value="60">60 minutes</option>' +
      '</select></label>' +
      '<div class="notice info">' + (liveLocked
        ? 'Connecting an account never enables live outreach. Live providers stay locked off (<span class="mono">live_providers_disabled</span>).'
        : (isProspectOutreachEnabled()
            ? 'Signing in via Hosted Auth verifies account ownership and keeps this sender disabled until you explicitly enable it.'
            : 'Signing in via Hosted Auth verifies account ownership and keeps this sender disabled until you explicitly enable it. Live LinkedIn and email delivery are restricted to approved test recipients only.')) + '</div>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Generate Hosted Auth link</button></div>' +
    '</form>'
  );
}

function openUnipileReconnectModal(s) {
  const { account } = unipileViewForSender(s);
  openDialog('Reconnect Unipile account',
    '<form id="unipileReconnectForm" data-id="' + esc(s.id) + '">' +
      '<div class="facts">' +
        '<div><span class="key">Sender</span><strong>' + esc(s.name) + '</strong></div>' +
        '<div><span class="key">Address</span><span class="mono">' + esc(s.address) + '</span></div>' +
        '<div><span class="key">Bound account</span><span class="mono">' + esc(account?.provider_account_id || 'Unknown') + '</span></div>' +
        '<div><span class="key">Status</span><span>' + esc(humanize(account?.status || 'unknown')) + (account?.provider_status ? ' (' + esc(account.provider_status) + ')' : '') + '</span></div>' +
        '<div><span class="key">Env ref</span><span class="mono">' + esc(s.credential_ref || 'Not set') + '</span></div>' +
      '</div>' +
      (account?.last_error_code || account?.last_error_detail
        ? '<div class="notice danger"><strong>Last error:</strong> ' + esc(account.last_error_detail || account.last_error_code) + '</div>'
        : '') +
      '<p>Generates a single-use Unipile Hosted Auth reconnect link using server-configured callback URLs. Reconnection completes automatically via the authenticated callback after verifying the account matches <span class="mono">' + esc(s.address) + '</span>. No raw credentials are entered in Harksome.</p>' +
      '<label>Session expiry<select name="ttl_minutes">' +
        '<option value="15">15 minutes</option>' +
        '<option value="30" selected>30 minutes</option>' +
        '<option value="60">60 minutes</option>' +
      '</select></label>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Generate reconnect link</button></div>' +
    '</form>'
  );
}

function openHostedAuthResultModal(s, started) {
  activeHostedSession = started ? { ...started, sender_id: s.id } : null;
  const safeUrl = safeExternalUrl(started?.url);
  const refreshAction = 'refreshHostedAuthStatus:' + s.id;
  openDialog(started?.flow_type === 'reconnect' ? 'Hosted Auth reconnect ready' : 'Hosted Auth connect ready',
    '<div class="notice info">This one-time Hosted Auth link is shown once and is never stored in PostgreSQL or audit logs.</div>' +
    '<div class="facts">' +
      '<div><span class="key">Sender</span><strong>' + esc(s.name) + '</strong></div>' +
      '<div><span class="key">Address</span><span class="mono">' + esc(s.address) + '</span></div>' +
      '<div><span class="key">Session ID</span><span class="mono wrap">' + esc(started?.session_id || '') + '</span></div>' +
      '<div><span class="key">Expires</span><span>' + esc(fmtDateTime(started?.expires_at)) + '</span></div>' +
    '</div>' +
    (safeUrl
      ? '<div class="urlbox"><a href="' + esc(safeUrl) + '" target="_blank" rel="noopener noreferrer">' + esc(safeUrl) + '</a>' +
          '<a class="btn sm pri" href="' + esc(safeUrl) + '" target="_blank" rel="noopener noreferrer">Open sign-in</a>' +
          act('copyHostedUrl', 'Copy link', 'btn sm') + '</div>'
      : '<div class="notice danger">Hosted Auth link unavailable or refused by URL safety check.</div>') +
    '<div id="hostedAuthStatus" class="notice">Finish authorization in the Unipile Hosted Auth window. Harksome binds the account automatically when Unipile delivers the authenticated callback to <span class="mono">/webhooks/unipile/hosted-auth</span> and verifies the mailbox or LinkedIn identity matches <span class="mono">' + esc(s.address) + '</span>. No manual session token or account ID entry is needed.</div>' +
    '<div class="error" role="alert" id="formError"></div>' +
    '<div class="ft">' +
      act('closeDialog', 'Close', 'btn') +
      act(refreshAction, 'Refresh Hosted Auth status', 'btn pri', 'refresh') +
    '</div>'
  );
  return [...$('pop').querySelectorAll('button[data-do]')].find(b => b.dataset.do === refreshAction) || null;
}

function openUnipileImportModal(s) {
  const { readiness } = unipileViewForSender(s);
  const blockers = Array.isArray(readiness?.blockers) ? readiness.blockers : [];
  const liveLocked = !isLiveTestMode() && (!readiness || blockers.includes('live_providers_disabled'));
  openDialog('Import existing Unipile account',
    '<form id="unipileImportForm" data-id="' + esc(s.id) + '">' +
      '<div class="facts">' +
        '<div><span class="key">Sender</span><strong>' + esc(s.name) + '</strong></div>' +
        '<div><span class="key">Channel</span><span>' + esc(humanize(s.channel)) + '</span></div>' +
        '<div><span class="key">Expected address</span><span class="mono">' + esc(s.address) + '</span></div>' +
        '<div><span class="key">Env ref</span><span class="mono">' + esc(s.credential_ref || 'Not set') + '</span></div>' +
      '</div>' +
      '<p>Matches an existing Unipile V2 account on the workspace-scoped API key and binds it to this sender only if its verified provider identity matches <span class="mono">' + esc(s.address) + '</span>. No new Hosted Auth sign-in or raw credentials are required.</p>' +
      '<div class="notice info">' + (liveLocked
        ? 'Importing an account never enables live outreach. Live providers stay locked off (<span class="mono">live_providers_disabled</span>). Disconnecting later defaults to local disconnect only so shared V2 accounts are not remotely revoked.'
        : (isProspectOutreachEnabled()
            ? 'Importing an account verifies ownership and keeps this sender disabled until you explicitly enable it. Disconnecting later defaults to local disconnect only so shared V2 accounts are not remotely revoked.'
            : 'Importing an account verifies ownership and keeps this sender disabled until you explicitly enable it. Live LinkedIn and email delivery remain restricted to approved test recipients only, and disconnecting later defaults to local disconnect only so shared V2 accounts are not remotely revoked.')) + '</div>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Import existing account</button></div>' +
    '</form>'
  );
}

function openUnipileDisconnectModal(s) {
  const { account } = unipileViewForSender(s);
  const defaultLocalOnly = s.credential_ref !== 'env:UNIPILE_SELF_SERVICE' &&
    (isUnipileV2() || isLiveTestMode() || Boolean(account?.capabilities?.imported));
  openDialog('Disconnect Unipile account?',
    '<form id="unipileDisconnectForm" data-id="' + esc(s.id) + '">' +
      '<div class="facts">' +
        '<div><span class="key">Sender</span><strong>' + esc(s.name) + '</strong></div>' +
        '<div><span class="key">Bound account</span><span class="mono">' + esc(account?.provider_account_id || 'Unknown') + '</span></div>' +
        '<div><span class="key">Status</span><span>' + esc(humanize(account?.status || 'unknown')) + '</span></div>' +
      '</div>' +
      '<div class="notice">Disconnecting cancels any open Hosted Auth sessions and <strong>invalidates approved outreach plans</strong> referencing this sender.</div>' +
      (defaultLocalOnly
        ? '<div class="notice info"><strong>Local disconnect only (default for shared V2 accounts):</strong> Removes this binding in Harksome without revoking or deleting the remote account in Unipile.</div>'
        : '') +
      '<label class="check"><input type="checkbox" name="revoke_remote" id="uniRevokeRemote" ' + (defaultLocalOnly ? 'disabled' : 'checked') + '>' +
        (defaultLocalOnly ? 'Remote account stays connected in Unipile' : 'Revoke remote account in Unipile') + '</label>' +
      '<label class="check"><input type="checkbox" name="revoke_provider_session" id="uniRevokeSession" ' + (defaultLocalOnly ? 'disabled' : 'checked') + '>Also revoke provider mailbox / LinkedIn session</label>' +
      '<p>' + (defaultLocalOnly
        ? 'Leave both boxes unchecked to disconnect locally in Harksome only without making an external provider call.'
        : 'Uncheck remote revocation to disconnect locally in Harksome without making an external provider call.') + '</p>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Keep connected', 'btn') + '<button type="submit" class="btn pri">' + (defaultLocalOnly ? 'Disconnect locally' : 'Disconnect account') + '</button></div>' +
    '</form>'
  );
  const remoteEl = $('uniRevokeRemote');
  const sessEl = $('uniRevokeSession');
  const submitBtn = document.querySelector('#unipileDisconnectForm button[type="submit"]');
  if (remoteEl && sessEl) {
    remoteEl.onchange = () => {
      sessEl.disabled = !remoteEl.checked;
      if (!remoteEl.checked) sessEl.checked = false;
      if (defaultLocalOnly && submitBtn) {
        submitBtn.textContent = remoteEl.checked ? 'Disconnect and revoke' : 'Disconnect locally';
      }
    };
  }
}

async function openUnipileInspectModal(senderId) {
  const s = senderById(senderId);
  openDialog('Unipile readiness & details', '<p class="muted">Loading account readiness and session history…</p>');
  try {
    const res = await apiFetch('/api/command', { name: 'unipile_account_get', arguments: { sender_id: senderId } });
    const r = res.readiness || {};
    const acc = res.account || null;
    const sessions = Array.isArray(res.recent_sessions) ? res.recent_sessions : [];
    const blockers = r.blockers || [];
    const supported = r.supported_actions || [];
    const unsupported = r.unsupported_actions || [];
    const connMeta = unipileConnectionMeta(r.connection_status);

    const blockerHtml = blockers.length
      ? '<ul class="blocker-list">' + blockers.map(b => '<li>' + I('alert') + '<span>' + esc(unipileBlockerLabel(b)) + '</span></li>').join('') + '</ul>'
      : '<p class="muted">No blockers reported.</p>';

    const unsupportedHtml = unsupported.length
      ? unsupported.map(u => '<div class="touch" style="margin-top:8px"><strong>' + esc(humanize(u.action)) + '</strong><p style="margin:4px 0 0">' + esc(u.reason) + '</p></div>').join('')
      : '<p class="muted">None.</p>';

    const sessionsHtml = sessions.length
      ? sessions.map(sess => {
          const st = sess.completed_at ? 'Completed' : (sess.cancelled_at ? 'Cancelled' : (Date.parse(sess.expires_at) > Date.now() ? 'Open' : 'Expired'));
          return '<div class="touch" style="margin-top:8px">' +
            '<div class="touch-head"><strong>' + esc(humanize(sess.flow_type)) + ' session</strong>' + chip(st, st === 'Completed' ? 'good' : (st === 'Open' ? 'hold' : 'muted')) + '</div>' +
            '<small>Created ' + esc(fmtDateTime(sess.created_at)) + ' · Expires ' + esc(fmtDateTime(sess.expires_at)) +
              (sess.provider_account_id ? ' · Account ' + esc(sess.provider_account_id) : '') + '</small>' +
          '</div>';
        }).join('')
      : '<p class="muted">No Hosted Auth sessions recorded yet.</p>';

    const prospectsLive = isProspectOutreachEnabled();
    const deliveryReadyText = r.ready_for_delivery
      ? (prospectsLive ? 'Yes (live outreach enabled)' : (isLiveTestMode() ? 'Yes (restricted to approved test recipients)' : 'Yes'))
      : (blockers.includes('live_providers_disabled')
          ? 'No (live lock active)'
          : (!s?.enabled && r.credentials_configured && r.account_ready
              ? (prospectsLive ? 'No (enable sender to activate live delivery)' : 'No (enable sender to activate restricted live test)')
              : 'No (resolve blockers below)'));
    const showRestrictedNote = !prospectsLive && (isLiveTestMode() || !blockers.includes('live_providers_disabled'));

    openDialog((s?.name || 'Unipile sender') + ' · Readiness',
      '<div class="facts">' +
        '<div><span class="key">Connection</span>' + tag(connMeta.label, connMeta.cls) + '</div>' +
        '<div><span class="key">Account ready</span><span>' + (r.account_ready ? 'Yes' : 'No') + '</span></div>' +
        '<div><span class="key">Delivery ready</span><span>' + esc(deliveryReadyText) + '</span></div>' +
        '<div><span class="key">Env ref</span><span class="mono">' + esc(res.credential_ref || 'Not configured') + '</span></div>' +
        '<div><span class="key">Alias allowlisted</span><span>' + (r.credentials_configured ? 'Yes' : 'No') + '</span></div>' +
        (acc ? '<div><span class="key">Provider ID</span><span class="mono">' + esc(acc.provider_account_id) + ' (' + esc(acc.provider_type) + ')</span></div>' : '') +
        (acc?.capabilities?.verified_identity ? '<div><span class="key">Verified identity</span><span class="mono">' + esc(acc.capabilities.verified_identity) + '</span></div>' : '') +
        (acc?.provider_status ? '<div><span class="key">Provider status</span><span>' + esc(acc.provider_status) + '</span></div>' : '') +
      '</div>' +
      (showRestrictedNote
        ? '<div class="notice info"><strong>Restricted live TEST scope:</strong> Live LinkedIn and email delivery are restricted to server-approved test recipients on explicitly authorized routes only. The server blocks other live routes.</div>'
        : '') +
      (acc?.last_error_code || acc?.last_error_detail
        ? '<div class="notice danger"><strong>Account error' + (acc.last_error_code ? ' (' + esc(acc.last_error_code) + ')' : '') + ':</strong> ' + esc(acc.last_error_detail || acc.last_error_code) + '</div>'
        : '') +
      '<h3>Blockers (' + blockers.length + ')</h3>' + blockerHtml +
      '<h3>Supported actions</h3>' +
      (supported.length ? '<div class="sender-readiness">' + supported.map(a => chip(humanize(a), 'good')).join('') + '</div>' : '<p class="muted">None.</p>') +
      '<h3>Unsupported capabilities</h3>' + unsupportedHtml +
      '<h3>Recent Hosted Auth sessions (' + sessions.length + ')</h3>' + sessionsHtml +
      '<details><summary>Channel limits &amp; capabilities JSON</summary><pre>' + esc(JSON.stringify({ limits: sanitizeLimitsForDisplay(r.limits || {}), capabilities: sanitizeLimitsForDisplay(acc?.capabilities || {}) }, null, 2)) + '</pre></details>' +
      '<div class="ft">' + act('closeDialog', 'Close', 'btn pri') + '</div>'
    );
  } catch (e) {
    openDialog('Unipile readiness & details', '<p class="error">' + esc(e.message) + '</p><div class="ft">' + act('closeDialog', 'Close', 'btn') + '</div>');
  }
}

function openGoalForm(g = null, defaultActorId = '') {
  const enabledAgents = S.agents.filter(a => a.enabled);
  if (!g && !enabledAgents.length) {
    notify('Enable an external client in Settings first.', true);
    return;
  }
  const actorOpts = enabledAgents.map(a =>
    '<option value="' + esc(a.id) + '" ' + (a.id === defaultActorId ? 'selected' : '') + '>' + esc(a.name) + '</option>'
  ).join('');
  openDialog(g ? 'Edit goal' : 'New goal',
    '<form id="goalForm" data-id="' + esc(g?.id || '') + '" data-version="' + esc(g?.version || '') + '">' +
      '<label>Objective<input name="title" required maxlength="300" value="' + esc(g?.title || '') + '" placeholder="What should the external client achieve?"></label>' +
      (!g ? '<label>Assign to external client<select name="actor_id" required>' + actorOpts + '</select></label>' : '') +
      '<label>Context and boundaries<textarea name="notes" rows="4" maxlength="10000" placeholder="Audience, tone, constraints and what needs approval.">' + esc(g?.notes || '') + '</textarea></label>' +
      '<p>Connected agents read this goal when they connect over MCP. Saving a goal does not start a model or grant permissions.</p>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Save goal</button></div>' +
    '</form>'
  );
}

function openEventDetailDialog(eventId) {
  const e = S.events.find(x => String(x.id) === String(eventId));
  if (!e) return;
  const info = describeEvent(e);
  const d = e.detail || {};
  const c = contactById(e.contact_id);
  const links = [];
  if (c) links.push(navLink('goContact:' + c.id, 'View contact: ' + c.name));
  if (d.campaign_id && campaignById(d.campaign_id)) links.push(navLink('goCampaign:' + d.campaign_id, 'View campaign: ' + campaignById(d.campaign_id).name));
  if (e.kind.startsWith('record.') && d.id && recordById(d.id)) links.push(navLink('goRecord:' + d.id, 'View in Pipeline: ' + recordById(d.id).title));
  if (e.kind === 'campaign.saved' && d.id && campaignById(d.id)) links.push(navLink('goCampaign:' + d.id, 'View campaign: ' + campaignById(d.id).name));

  let evidenceBlock = '';
  if (e.kind === 'message.inbound' && d.body) {
    evidenceBlock = '<div class="callout"><strong>Customer reply</strong><p style="margin:6px 0 0">“' + esc(d.body) + '”</p><small>Source: ' + esc(d.source || 'Unknown') + '</small></div>';
  } else if (d.feedback) {
    evidenceBlock = '<div class="callout"><strong>Owner feedback</strong><p style="margin:6px 0 0">' + esc(d.feedback) + '</p></div>';
  } else if (d.evidence) {
    evidenceBlock = '<div class="callout"><strong>Consent evidence</strong><p style="margin:6px 0 0">' + esc(d.evidence) + '</p></div>';
  } else if (e.kind === 'memory.added' && d.text) {
    evidenceBlock = '<div class="callout"><strong>' + esc(humanize(d.category || 'Observation')) + '</strong><p style="margin:6px 0 0">' + esc(d.text) + '</p><small>Source: ' + esc(d.source || 'Unknown') + '</small></div>';
  } else if (d.reason) {
    evidenceBlock = '<div class="callout"><strong>Reason</strong><p style="margin:6px 0 0">' + esc(d.reason) + '</p></div>';
  }

  openDialog(info.title,
    '<small>Event #' + esc(e.id) + ' · ' + esc(e.actor) + ' · ' + esc(fmtDateTime(e.created_at)) + '</small>' +
    (info.summary ? '<p>' + esc(info.summary) + '</p>' : '') +
    evidenceBlock +
    (links.length ? '<div style="display:flex;flex-direction:column;gap:6px;margin-top:14px">' + links.join('') + '</div>' : '') +
    '<details><summary>Raw event record</summary><pre>' + esc(JSON.stringify(e, null, 2)) + '</pre></details>'
  );
}

async function openHistoryDialog(kind, id) {
  openDialog(humanize(kind) + ' version history', '<p class="muted">Loading append-only version history…</p>');
  try {
    const res = await apiFetch('/api/command', { name: 'outreach_history', arguments: { kind, id, limit: 25 } });
    const rows = res.versions || [];
    const body = rows.length
      ? rows.map(v =>
          '<div class="touch" style="margin-top:10px">' +
            '<div class="touch-head"><strong>Version ' + esc(v.version) + '</strong><small>' + esc(v.actor) + ' · ' + esc(fmtDateTime(v.created_at)) + '</small></div>' +
            '<details style="margin-top:6px"><summary>Snapshot</summary><pre>' + esc(JSON.stringify(v.snapshot, null, 2)) + '</pre></details>' +
          '</div>'
        ).join('')
      : '<p class="muted">No saved versions recorded.</p>';
    openDialog(humanize(kind) + ' version history', '<p>Append-only audit history stored by PostgreSQL.</p>' + body);
  } catch (e) {
    openDialog(humanize(kind) + ' version history', '<p class="error">' + esc(e.message) + '</p>');
  }
}

// ---------- Outreach Oversight Dialogs ----------

function grantSenderOptionsHtml(channel, selectedSenderId = '', existing = null) {
  const matching = S.senders.filter(s => s.channel === channel);
  const hasSelected = selectedSenderId && matching.some(s => s.id === selectedSenderId);
  const extra = selectedSenderId && !hasSelected
    ? '<option value="' + esc(selectedSenderId) + '" selected>' + esc(existing?.sender_name || selectedSenderId) + ' (unlisted)</option>'
    : '';
  if (!matching.length && !extra) {
    return '<option value="">No ' + esc(humanize(channel).toLowerCase()) + ' sender configured</option>';
  }
  const prospectsLive = isProspectOutreachEnabled();
  return extra + matching.map(s =>
    '<option value="' + esc(s.id) + '" ' + (s.id === selectedSenderId ? 'selected' : '') + '>' +
    esc(s.name) + ' · ' + esc(s.address) +
    ' (' + esc(s.availability === 'live' ? (prospectsLive ? 'Live' : 'Live test') : humanize(s.availability)) + ')</option>'
  ).join('');
}

function grantAudienceOptionsHtml(campaignId, fallbackAudienceId = '', existing = null) {
  const camp = campaignId ? outreachCampaignById(campaignId) : null;
  const linkedId = camp?.audience_id || '';
  const audiences = outreachAudiences();
  if (linkedId) {
    const aud = outreachAudienceById(linkedId);
    const ver = aud?.version ?? (existing?.audience_id === linkedId ? existing.audience_version : null);
    const name = aud?.name || (existing?.audience_id === linkedId ? existing.audience_name : linkedId);
    return {
      html: '<option value="' + esc(linkedId) + '" data-version="' + esc(ver ?? '') + '" selected>' +
        esc(name) + (ver !== null ? ' (v' + esc(ver) + ')' : '') + '</option>',
      version: ver
    };
  }
  const selId = fallbackAudienceId || audiences[0]?.id || '';
  const selAud = selId ? outreachAudienceById(selId) : null;
  const ver = selAud?.version ?? (existing?.audience_id === selId ? existing.audience_version : null);
  const extra = selId && !audiences.some(u => u.id === selId)
    ? '<option value="' + esc(selId) + '" data-version="' + esc(ver ?? '') + '" selected>' + esc(existing?.audience_name || selId) + ' (unlisted)</option>'
    : '';
  return {
    html: extra + audiences.map(u =>
      '<option value="' + esc(u.id) + '" data-version="' + esc(u.version ?? '') + '" ' + (u.id === selId ? 'selected' : '') + '>' +
      esc(u.name) + (u.version !== null ? ' (v' + esc(u.version) + ')' : '') + '</option>'
    ).join(''),
    version: ver
  };
}

function syncGrantFormGuidance() {
  const f = $('grantForm');
  if (!f || f.dataset.id) return;
  const agentEl = $('grantAgent');
  const scopeEl = $('grantScopeSelect');
  const channelEl = $('grantChannel');
  const campLabelEl = $('grantCampaignLabel');
  const scopeHintEl = $('grantScopeHint');
  const channelHintEl = $('grantChannelHint');
  if (!agentEl || !scopeEl) return;

  const ag = agentById(agentEl.value);
  const canStanding = agentCanUseStandingGrants(ag);
  const standingOpt = [...scopeEl.options].find(o => o.value === 'standing');
  if (standingOpt) standingOpt.disabled = !canStanding;
  if (!canStanding && scopeEl.value === 'standing') {
    scopeEl.value = 'campaign';
  }
  const scope = scopeEl.value === 'standing' ? 'standing' : 'campaign';
  if (campLabelEl) {
    campLabelEl.textContent = scope === 'standing' ? 'Anchor campaign' : 'Campaign';
  }
  if (scopeHintEl) {
    if (scope === 'standing') {
      scopeHintEl.className = 'notice info scope-hint';
      scopeHintEl.textContent = 'Standing grant: reuses this frozen audience snapshot across campaigns under the same daily, touch and total caps. An anchor campaign is still required.';
    } else if (!ag || !ag.enabled) {
      scopeHintEl.className = 'notice scope-hint';
      scopeHintEl.textContent = (ag?.name || 'This client') + ' has workspace access off. Enable access and Campaign or Autonomous mode in Connected agents before issuing grants.';
    } else if (ag.send_mode === 'deny') {
      scopeHintEl.className = 'notice scope-hint';
      scopeHintEl.textContent = ag.name + ' is independently blocked from messaging. Unblock it in Connected agents before issuing grants.';
    } else if (ag.send_mode === 'review') {
      scopeHintEl.className = 'notice scope-hint';
      scopeHintEl.textContent = ag.name + ' is in Review mode. Switch to Campaign (or Autonomous for standing grants) in Connected agents for grant-backed execution.';
    } else if (!canStanding) {
      scopeHintEl.className = 'notice info scope-hint';
      scopeHintEl.textContent = 'Campaign scope applies only to this campaign. Standing scope across campaigns requires Autonomous mode in Connected agents.';
    } else {
      scopeHintEl.className = 'notice info scope-hint';
      scopeHintEl.textContent = 'Campaign scope applies only to this campaign. Select Standing to cover future campaigns for this same frozen audience.';
    }
  }
  if (channelHintEl && channelEl) {
    if (channelEl.value === 'linkedin') {
      channelHintEl.hidden = false;
      channelHintEl.textContent = 'Human LinkedIn approval: live Unipile LinkedIn delivery still requires individual owner approval, and LinkedIn invitations remain manual handoff in LinkedIn.';
    } else {
      channelHintEl.hidden = true;
      channelHintEl.textContent = '';
    }
  }
}

function openGrantForm(existing = null) {
  const out = outreachState();
  if (!out) return;
  const pausedNotices = [];
  if (!out.prospects_enabled) {
    pausedNotices.push('<div class="notice"><strong>Prospect outreach is currently paused.</strong> Saving a grant records owner authority only; server switches keep prospect outreach off until enabled separately.</div>');
  }
  if (!out.autonomy_enabled) {
    pausedNotices.push('<div class="notice"><strong>Server autonomy is paused.</strong> Grant execution requires the server autonomy switch to be enabled; the server validates every grant request.</div>');
  }
  const pausedNotice = pausedNotices.join('');
  const defaultExpiry = existing?.expires_at || new Date(Date.now() + 7 * 24 * 60 * 60 * 1000).toISOString();

  if (existing) {
    const isStanding = existing.scope === 'standing';
    openDialog('Edit outreach grant',
      '<form id="grantForm" data-id="' + esc(existing.id) + '" data-version="' + esc(existing.version ?? '') + '">' +
        pausedNotice +
        '<div class="facts">' +
          '<div><span class="key">Client</span><strong>' + esc(existing.agent_name) + '</strong></div>' +
          '<div><span class="key">Scope</span><span>' + (isStanding ? 'Standing (same frozen audience across campaigns)' : 'Campaign (single campaign)') + '</span></div>' +
          '<div><span class="key">' + (isStanding ? 'Anchor' : 'Campaign') + '</span><span>' + esc(existing.campaign_name) + '</span></div>' +
          '<div><span class="key">Audience</span><span>' + esc(existing.audience_name) + (existing.audience_version !== null ? ' (v' + esc(existing.audience_version) + ')' : '') + '</span></div>' +
          '<div><span class="key">Sender</span><span>' + esc(existing.sender_name) + ' · ' + esc(humanize(existing.channel)) + '</span></div>' +
        '</div>' +
        '<div class="field-triple">' +
          '<label>Max new / day<input name="max_new_contacts_per_day" type="number" min="1" max="1000" step="1" required value="' + esc(existing.max_new_contacts_per_day ?? DEFAULT_GRANT_DAILY_LIMIT) + '"></label>' +
          '<label>Max touches<input name="max_touches" type="number" min="1" max="50" step="1" required value="' + esc(existing.max_touches ?? 3) + '"></label>' +
          '<label>Total budget<input name="total_budget" type="number" min="1" max="100000" step="1" required value="' + esc(existing.total_budget ?? 100) + '"></label>' +
        '</div>' +
        '<label>Expires at (local time converted to UTC)<input name="expires_at" type="datetime-local" required value="' + esc(toDateTimeLocalValue(defaultExpiry)) + '"></label>' +
        '<p>Editing updates limits and expiry for this grant version. To change client, scope, campaign, sender or channel, revoke and create a new grant.</p>' +
        '<div class="error" role="alert" id="formError"></div>' +
        '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Save grant</button></div>' +
      '</form>'
    );
    return;
  }

  const campaigns = outreachCampaigns();
  const audiences = outreachAudiences();
  const eligibleSenders = S.senders.filter(s => s.channel === 'email' || s.channel === 'linkedin');
  if (!S.agents.length || !campaigns.length || !audiences.length || !eligibleSenders.length) {
    notify('Need at least one agent, campaign, audience and email/LinkedIn sender before creating a grant.', true);
    return;
  }

  const agentId = agentById(selectedAgentId)?.id || S.agents[0]?.id || '';
  const agentOpts = S.agents.map(a => {
    const statusLabel = !a.enabled
      ? 'Access off'
      : (a.send_mode === 'deny' ? 'Blocked' : autonomyModeLabel(agentAutonomyMode(a)));
    return '<option value="' + esc(a.id) + '" ' + (a.id === agentId ? 'selected' : '') + '>' +
      esc(a.name) + ' (' + esc(statusLabel) + ')</option>';
  }).join('');

  const campaignId = campaigns[0]?.id || '';
  const campaignOpts = campaigns.map(c =>
    '<option value="' + esc(c.id) + '" ' + (c.id === campaignId ? 'selected' : '') + '>' +
    esc(c.name) + (c.version !== null ? ' (v' + esc(c.version) + ')' : '') + '</option>'
  ).join('');

  const audSpec = grantAudienceOptionsHtml(campaignId, '', null);
  const defaultChannel = eligibleSenders.some(s => s.channel === 'email') ? 'email' : 'linkedin';
  const channelOpts = OUTREACH_CHANNEL_OPTIONS.map(([v, label]) =>
    '<option value="' + esc(v) + '" ' + (v === defaultChannel ? 'selected' : '') + '>' + esc(label) + '</option>'
  ).join('');
  const defaultSenderId = S.senders.find(s => s.channel === defaultChannel)?.id || '';

  openDialog('New outreach grant',
    '<form id="grantForm" data-id="" data-version="">' +
      pausedNotice +
      '<div class="field-pair">' +
        '<label>External client<select name="agent_id" id="grantAgent" required>' + agentOpts + '</select></label>' +
        '<label>Grant scope<select name="scope" id="grantScopeSelect" required>' +
          '<option value="campaign" selected>Campaign (single campaign · default)</option>' +
          '<option value="standing">Standing (same frozen audience across campaigns)</option>' +
        '</select></label>' +
      '</div>' +
      '<div id="grantScopeHint" class="notice info scope-hint"></div>' +
      '<div class="field-pair">' +
        '<label><span id="grantCampaignLabel">Campaign</span><select name="campaign_id" id="grantCampaign" required>' + campaignOpts + '</select></label>' +
        '<label>Frozen audience<select id="grantAudience" required>' + audSpec.html + '</select></label>' +
      '</div>' +
      '<input type="hidden" name="audience_version" id="grantAudienceVersion" value="' + esc(audSpec.version ?? '') + '">' +
      '<div class="field-pair">' +
        '<label>Channel<select name="channel" id="grantChannel" required>' + channelOpts + '</select></label>' +
        '<label>Sender account<select name="sender_id" id="grantSender" required>' + grantSenderOptionsHtml(defaultChannel, defaultSenderId, null) + '</select></label>' +
      '</div>' +
      '<div id="grantChannelHint" class="notice scope-hint" hidden></div>' +
      '<div class="field-triple">' +
        '<label>Max new / day<input name="max_new_contacts_per_day" type="number" min="1" max="1000" step="1" required value="' + esc(DEFAULT_GRANT_DAILY_LIMIT) + '"></label>' +
        '<label>Max touches<input name="max_touches" type="number" min="1" max="50" step="1" required value="3"></label>' +
        '<label>Total budget<input name="total_budget" type="number" min="1" max="100000" step="1" required value="100"></label>' +
      '</div>' +
      '<label>Expires at (local time converted to UTC)<input name="expires_at" type="datetime-local" required value="' + esc(toDateTimeLocalValue(defaultExpiry)) + '"></label>' +
      '<p>Grants bind one client, anchor campaign, its frozen audience version, sender and channel (email or LinkedIn). The server validates every limit and workspace switch.</p>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + '<button type="submit" class="btn pri">Create grant</button></div>' +
    '</form>'
  );
  syncGrantFormGuidance();
}

function openGrantRevokeModal(grant) {
  if (!grant) return;
  const isStanding = grant.scope === 'standing';
  openDialog('Revoke outreach grant?',
    '<form id="grantRevokeForm" data-id="' + esc(grant.id) + '" data-version="' + esc(grant.version ?? '') + '">' +
      '<div class="facts">' +
        '<div><span class="key">Client</span><strong>' + esc(grant.agent_name) + '</strong></div>' +
        '<div><span class="key">Scope</span><span>' + (isStanding ? 'Standing (same frozen audience across campaigns)' : 'Campaign (single campaign)') + '</span></div>' +
        '<div><span class="key">' + (isStanding ? 'Anchor' : 'Campaign') + '</span><span>' + esc(grant.campaign_name) + '</span></div>' +
        '<div><span class="key">Audience</span><span>' + esc(grant.audience_name) + (grant.audience_version !== null ? ' (v' + esc(grant.audience_version) + ')' : '') + '</span></div>' +
        '<div><span class="key">Sender</span><span>' + esc(grant.sender_name) + ' · ' + esc(humanize(grant.channel)) + '</span></div>' +
        '<div><span class="key">Grant ID</span><span class="mono wrap">' + esc(grant.id) + (grant.version !== null ? ' · v' + esc(grant.version) : '') + '</span></div>' +
      '</div>' +
      '<div class="notice danger">Revoking this grant removes its outreach authority immediately once confirmed by the server.</div>' +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' + act('closeDialog', 'Keep grant', 'btn') + '<button type="submit" class="btn red pri-danger">Revoke grant</button></div>' +
    '</form>'
  );
}

function openNewsletterAuthorizeModal(edition, approve = true) {
  if (!edition) return;
  const out = outreachState() || {};
  const st = outreachEditionStatusMeta(edition.status);
  const dateText = fmtEditionDate(edition.scheduled_at);
  const countLabel = edition.recipient_count + ' recipient' + (edition.recipient_count === 1 ? '' : 's');

  openDialog(approve ? 'Authorize newsletter edition?' : 'Reject newsletter edition?',
    '<form id="newsletterAuthorizeForm" data-id="' + esc(edition.id) + '" data-approve="' + (approve ? 'true' : 'false') + '">' +
      '<div class="facts">' +
        '<div><span class="key">Subject</span><strong>' + esc(edition.subject) + '</strong></div>' +
        '<div><span class="key">Topic</span><span>' + esc(humanize(edition.topic)) + '</span></div>' +
        (edition.heading && edition.heading !== edition.subject ? '<div><span class="key">Heading</span><span>' + esc(edition.heading) + '</span></div>' : '') +
        (edition.preheader ? '<div><span class="key">Preheader</span><span>' + esc(edition.preheader) + '</span></div>' : '') +
        '<div><span class="key">Exact count</span><strong>' + esc(countLabel) + '</strong></div>' +
        '<div><span class="key">Scheduled</span><span>' + esc(dateText) + '</span></div>' +
        '<div><span class="key">Delivery</span>' + chip(st.label, st.cls) + '</div>' +
        '<div><span class="key">Resend</span>' + chip(out.resend_ready ? 'Resend ready' : 'Resend not ready', out.resend_ready ? 'good' : 'hold') + '</div>' +
        '<div><span class="key">SHA-256</span><span class="mono wrap">' + esc(edition.content_sha256 || 'Missing') + '</span></div>' +
      '</div>' +
      '<details><summary>Review full newsletter body</summary><p class="bodycopy" style="margin-top:10px">' + esc(edition.body_text) + '</p></details>' +
      (approve
        ? (!out.resend_ready ? '<div class="notice danger">Connect Resend before approving this edition.</div>' : '') +
          (!out.newsletter_broadcasts_enabled ? '<div class="notice">Newsletter broadcasts are paused. Only the test address can receive this edition.</div>' : '') +
          '<label class="check" style="margin-top:16px">' +
            '<input type="checkbox" name="confirm_authorize" id="confirmNewsletterAuth" required>' +
            '<span>I explicitly confirm authorizing “' + esc(edition.subject) + '” (' + esc(humanize(edition.topic)) + ') for exactly ' + esc(countLabel) + '.</span>' +
          '</label>'
        : '<div class="notice">Rejecting cancels this pending newsletter edition without sending. Rejecting is allowed even when Resend is paused or not ready.</div>') +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' +
        act('closeDialog', 'Cancel', 'btn') +
        '<button type="submit" id="newsletterAuthSubmit" class="btn ' + (approve ? 'pri' : 'red') + '" ' + (approve ? 'disabled' : '') + '>' +
          (approve ? I('check') + 'Confirm authorization' : I('x') + 'Reject edition') +
        '</button>' +
      '</div>' +
    '</form>'
  );
}

function openInviteRecordModal(inv, outcome) {
  if (!inv) return;
  const isSent = outcome === 'sent';

  openDialog(isSent ? 'Mark LinkedIn invitation as sent?' : 'Cancel LinkedIn invitation handoff?',
    '<form id="inviteRecordForm" data-id="' + esc(inv.id) + '" data-version="' + esc(inv.version ?? '') + '" data-outcome="' + esc(outcome) + '">' +
      '<div class="facts">' +
        '<div><span class="key">Contact</span><strong>' + esc(inv.contact_name) + '</strong></div>' +
        (inv.company ? '<div><span class="key">Company</span><span>' + esc(inv.company) + '</span></div>' : '') +
        (inv.linkedin_url ? '<div><span class="key">Profile</span><span class="wrap">' + esc(inv.linkedin_url) + '</span></div>' : '') +
        '<div><span class="key">Handoff ID</span><span class="mono wrap">' + esc(inv.id) + (inv.version !== null ? ' · v' + esc(inv.version) : '') + '</span></div>' +
      '</div>' +
      (isSent
        ? '<div class="notice info"><strong>Manual record only.</strong> Harksome never sends LinkedIn invitations automatically. Confirm only after you have manually sent this invitation on LinkedIn.</div>' +
          '<label class="check"><input type="checkbox" name="confirm_sent" id="confirmInviteSent" required><span>I manually sent this LinkedIn invitation myself.</span></label>'
        : '<div class="notice">Cancelling removes this prepared handoff from your Inbox queue without sending anything on LinkedIn.</div>') +
      '<div class="error" role="alert" id="formError"></div>' +
      '<div class="ft">' +
        act('closeDialog', 'Back', 'btn') +
        '<button type="submit" id="inviteRecordSubmit" class="btn ' + (isSent ? 'pri' : 'red') + '" ' + (isSent ? 'disabled' : '') + '>' +
          (isSent ? I('check') + 'Mark sent manually' : I('x') + 'Cancel invitation') +
        '</button>' +
      '</div>' +
    '</form>'
  );
}

// ---------- Action Dispatcher ----------

async function dispatch(action) {
  if (!S && action !== 'closeDialog') return;
  const parts = action.split(':');
  const cmd = parts[0];
  const p1 = parts[1];
  const p2 = parts[2];
  const p3 = parts[3];

  switch (cmd) {
    case 'closeDialog':
      closeDialog();
      return;
    case 'helpdesk': return openSupport('support');
    case 'agentMandates': {
      const workspaceId = S.tenant.current;
      const session = token;
      if (!S.tenant?.organization?.owner) return;
      return window.CometMandates.open({
        agents: S.agents, workspaceId, workspaceName: S.tenant.workspaces.find(w => w.id === workspaceId)?.name,
        oauth: cookieSession() ? {
          list: async () => (await apiFetch('/oauth/grants')).grants,
          revoke: id => {
            if (session !== token || S?.tenant?.current !== workspaceId) throw Error('Workspace changed.');
            return apiFetch('/oauth/grants/revoke', { grant_id: id });
          }
        } : undefined,
        call: async payload => {
          if (session !== token || S?.tenant?.current !== workspaceId) throw Error('Workspace changed.');
          return apiFetch('/api/mandates', payload, true);
        }
      });
    }
    case 'agentLinks':
    case 'unlinkAgent':
    case 'setupDomain':
    case 'verifyDomain':
      try {
        if (cmd === 'unlinkAgent') await tenantCall('agent_unlink',{agent_id:p1,workspace_id:p2});
        if (cmd === 'verifyDomain') await tenantCall('sender_verify_domain');
        if (cmd === 'agentLinks' || cmd === 'unlinkAgent') await showAgentAccess();
        else await showSenderSetup();
      } catch (err) { if ($('formError')) $('formError').textContent=err.message; else notify(err.message,true); }
      return;
    case 'signOut':
      if (cookieSession()) {
        const response = await loginRequest('logout', {}).catch(() => null);
        if (!response?.ok) { notify('Could not sign out. Please try again.', true); return; }
      }
      signOut('');
      return;
    case 'refreshNow':
      closeDialog();
      await refresh(false);
      if (page === 'Settings' && settingsTab === 1) await loadUnipileAccounts(false);
      notify('Workspace refreshed');
      return;
    case 'workspace':
      openWorkspaceDialog();
      return;
    case 'more':
      openDialog('More',
        act('nav:Activity', I('Activity') + '<span class="grow"><strong>Activity</strong><small>Changes and outcomes with evidence</small></span>' + I('right'), 'result') +
        act('nav:Settings', I('Settings') + '<span class="grow"><strong>Settings</strong><small>Connected agents, grants, Unipile and goals</small></span>' + I('right'), 'result') +
        act('workspace', I(isLiveTestMode() ? 'shield' : 'flask') + '<span class="grow"><strong>' + (isProspectOutreachEnabled() ? 'Workspace &amp; live outreach' : (isLiveTestMode() ? 'Workspace &amp; live test mode' : 'Workspace &amp; simulation')) + '</strong><small>' + esc(S.workspace) + '</small></span>' + I('right'), 'result')
      );
      return;
    case 'search':
      openDialog('Search Harksome',
        '<input type="search" id="globalSearch" aria-label="Search Harksome" placeholder="People, deals, campaigns, goals, clients…">' +
        '<div class="res" id="searchResults"></div>'
      );
      buildSearchRows('');
      return;
    case 'nav':
      closeDialog();
      moveTo(p1, false);
      arrive(0);
      if (p1 === 'Settings' && settingsTab === 1) loadUnipileAccounts(false);
      return;
    case 'back':
      if (!goBack) return;
      {
        const prev = goBack;
        page = prev.page;
        historyView = prev.historyView;
        openKey = prev.openKey;
        selectedPersonId = prev.selectedPersonId;
        viewingPerson = prev.viewingPerson;
        peopleFilter = prev.peopleFilter;
        campaignTab = prev.campaignTab;
        selectedCampaignId = prev.selectedCampaignId;
        viewingCampaign = prev.viewingCampaign;
        pipelineKind = prev.pipelineKind;
        pipelineStage = prev.pipelineStage;
        selectedRecordId = prev.selectedRecordId;
        activityQuery = prev.activityQuery;
        activityActor = prev.activityActor;
        activityCategory = prev.activityCategory;
        settingsTab = prev.settingsTab;
        selectedAgentId = prev.selectedAgentId;
        grantFilter = prev.grantFilter || 'active';
        goBack = prev.goBack;
        arrive(prev.scroll || 0);
      }
      return;

    // Cross-screen contextual navigation (pushes back stack)
    case 'intelligence':
      return globalThis.openIntelligence(p1 || '');
    case 'goContact':
      closeDialog();
      if (!loadedContactById(p1)) {
        try {
          await loadExtraContact(p1);
        } catch (e) {
          notify('Could not load contact: ' + e.message, true);
          return;
        }
      }
      moveTo('People', true);
      selectedPersonId = p1;
      viewingPerson = true;
      peopleFilter = '';
      arrive(0);
      return;
    case 'goCampaign':
      closeDialog();
      moveTo('Campaigns', true);
      campaignTab = 0;
      selectedCampaignId = p1;
      viewingCampaign = true;
      arrive(0);
      return;
    case 'goRecord': {
      closeDialog();
      const rec = recordById(p1);
      if (!rec) return;
      moveTo('Pipeline', true);
      pipelineKind = rec.kind;
      selectedRecordId = rec.id;
      arrive(0);
      return;
    }
    case 'openRecord': {
      const rec = recordById(p1);
      if (!rec) return;
      moveTo('Pipeline', true);
      pipelineKind = rec.kind;
      selectedRecordId = rec.id;
      arrive(0);
      return;
    }
    case 'goAgent':
      closeDialog();
      moveTo('Settings', true);
      settingsTab = 0;
      selectedAgentId = p1;
      arrive(0);
      return;
    case 'goAccounts':
      closeDialog();
      moveTo('Settings', true);
      settingsTab = 1;
      arrive(0);
      loadUnipileAccounts(false);
      return;
    case 'openGoal': {
      closeDialog();
      const g = goalById(p1);
      if (!g) return;
      openDialog(g.title,
        '<div class="line">' + tag(humanize(g.status), g.status === 'active' ? '' : (g.status === 'paused' ? 'hold' : 'muted')) + '<span class="meta">· ' + esc(g.agent) + '</span></div>' +
        '<p>' + esc(g.notes || 'No context notes.') + '</p>' +
        '<div class="ft">' +
          act('goGoals', 'All goals', 'btn') +
          act('editGoal:' + g.id, 'Edit goal', 'btn pri', 'edit') +
        '</div>'
      );
      return;
    }
    case 'goGoals':
      closeDialog();
      moveTo('Settings', true);
      settingsTab = 2;
      arrive(0);
      return;
    case 'openInboxItem': {
      closeDialog();
      const fullKey = p1 + ':' + p2;
      const item = inboxItems().find(x => x.key === fullKey);
      moveTo('Inbox', true);
      historyView = item ? !item.needsReview : false;
      openKey = fullKey;
      arrive(0);
      document.querySelector('.card.open')?.scrollIntoView({ block: 'nearest' });
      return;
    }

    // Inbox controls
    case 'scope': {
      const nextHist = p1 === '1';
      if (historyView === nextHist) return;
      historyView = nextHist;
      openKey = nextHist ? '' : null;
      show(action);
      return;
    }
    case 'toggleCard': {
      const key = p1 + ':' + p2;
      openKey = openKey === key ? '' : key;
      show(action);
      const el = document.querySelector('[data-do="' + CSS.escape(action) + '"]');
      if (el) {
        const top = el.getBoundingClientRect().top;
        if (top < 0 || top > 180) el.scrollIntoView({ block: 'start' });
      }
      return;
    }
    case 'approveAction':
      await sendCommand('approval_decide', { id: p1, approve: true },
        'Approved · Simulation recorded, no email sent.',
        () => { openKey = null; });
      return;
    case 'declineAction':
      await sendCommand('approval_decide', { id: p1, approve: false }, 'Declined · No email sent.', () => { openKey = null; });
      return;
    case 'reviseAction': {
      const a = actionById(p1);
      if (a) openRevisionDialog('action', a.id, '', a.agent, a.subject);
      return;
    }
    case 'editionAudience': {
      const e = editionById(p1);
      if (!e) return;
      const rows = (e.recipients || []).map(r => {
        const c = contactById(r.contact_id);
        const displayName = c?.name || r.contact_name || r.recipient;
        return act('goContact:' + r.contact_id,
          avatar(displayName, r.contact_id, 'small') +
          '<span class="grow"><strong>' + esc(displayName) + '</strong><small>' + esc(r.recipient) + ' · ' + esc(humanize(r.status)) + '</small></span>' +
          I('right'),
          'result'
        );
      }).join('');
      openDialog(humanize(e.topic), '<p>' + esc(e.recipients.length) + ' subscriber(s) included. Suppressed contacts are excluded.</p>' + rows);
      return;
    }
    case 'approveEdition': {
      const e = editionById(p1);
      if (!e) return;
      const pendingRecs = (e.recipients || []).filter(r => r.status === 'pending');
      const rows = pendingRecs.map(r => {
        const c = contactById(r.contact_id);
        const displayName = c?.name || r.contact_name || r.recipient;
        return '<div class="result">' + avatar(displayName, r.contact_id, 'small') +
          '<span class="grow"><strong>' + esc(displayName) + '</strong><small>' + esc(r.recipient) + '</small></span></div>';
      }).join('');
      openDialog('Approve ' + pendingRecs.length + ' email' + (pendingRecs.length === 1 ? '' : 's') + '?',
        '<p>Each subscriber below will receive a separate simulated copy of <strong>' + esc(humanize(e.topic)) + '</strong>. No external email will be sent.</p>' +
        rows +
        '<div class="error" role="alert" id="formError"></div>' +
        '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + act('confirmEdition:' + e.id, 'Approve ' + pendingRecs.length + ' email' + (pendingRecs.length === 1 ? '' : 's'), 'btn pri', 'check') + '</div>'
      );
      return;
    }
    case 'confirmEdition':
      await runMutation('/api/console/edition-decide', { id: p1, approve: true },
        r => 'Approved ' + r.updated + ' email(s)' + (r.skipped ? ' (' + r.skipped + ' skipped)' : '') + ' · Simulation only',
        () => { openKey = null; });
      return;
    case 'declineEdition':
      await runMutation('/api/console/edition-decide', { id: p1, approve: false }, 'Edition declined · No email sent.', () => { openKey = null; });
      return;
    case 'reviseEdition': {
      const e = editionById(p1);
      if (e) openRevisionDialog('edition', e.id, '', e.agent, e.subject);
      return;
    }
    case 'approvePlan':
      await sendCommand('plan_decide', { id: p1, version: Number(p2), approve: true },
        isProspectOutreachEnabled()
          ? 'Plan approved · Live outreach enabled.'
          : (isLiveTestMode() ? 'Plan approved · Restricted live test mode (approved test recipients only).' : 'Plan approved · Simulation only.'),
        () => { openKey = null; });
      return;
    case 'declinePlan':
      await sendCommand('plan_decide', { id: p1, version: Number(p2), approve: false }, 'Plan declined.', () => { openKey = null; });
      return;
    case 'revisePlan': {
      const p = planById(p1);
      const c = p ? contactById(p.contact_id) : null;
      if (p) openRevisionDialog('plan', p.id, p.version, p.agent, 'Plan v' + p.version + (c ? ' for ' + c.name : ''));
      return;
    }
    case 'deliveryCheck':
      await sendCommand('delivery_check', { id: p1 }, 'Checking with provider · No resend occurs.', () => {
        issueErrors.delete(p1);
      }, {
        onError: err => {
          issueErrors.set(p1, err.message);
          render();
        }
      });
      return;
    case 'openDeliveryResolve':
      openDeliveryResolveDialog(p1, p2);
      return;
    case 'confirmDeliveryResolve':
      await sendCommand('delivery_resolve', { id: p1, outcome: p2 }, 'Delivery decision authorized and saved.', () => {
        issueErrors.delete(p1);
        openKey = null;
      }, {
        onError: err => {
          issueErrors.set(p1, err.message);
          render();
        }
      });
      return;
    case 'dismissIssueErr':
      issueErrors.delete(p1);
      render();
      return;

    // People controls
    case 'selectPerson':
      selectedPersonId = p1;
      viewingPerson = true;
      show(action);
      if (innerWidth <= 890) {
        scroller()?.scrollTo(0, 0);
        document.querySelector('[data-do="peopleBack"]')?.focus({ preventScroll: true });
      }
      return;
    case 'peopleBack':
      viewingPerson = false;
      show('selectPerson:' + selectedPersonId);
      return;
    case 'clearPeople':
      peopleFilter = '';
      show();
      $('peopleSearch')?.focus();
      return;
    case 'newContact':
      openContactForm(null);
      return;
    case 'editContact':
      if (contactById(p1)) openContactForm(contactById(p1));
      return;
    case 'setAddress':
      if (contactById(p1)) openAddressForm(contactById(p1));
      return;
    case 'manageTopics':
      if (contactById(p1)) openConsentForm(contactById(p1));
      return;
    case 'recordReply':
      if (contactById(p1)) openReplyForm(contactById(p1));
      return;
    case 'addMemory':
      if (contactById(p1)) openMemoryForm(contactById(p1));
      return;

    // Campaigns controls
    case 'campTab':
      campaignTab = Number(p1);
      viewingCampaign = false;
      show(action);
      return;
    case 'selectCampaign':
      selectedCampaignId = p1;
      viewingCampaign = true;
      show(action);
      if (innerWidth <= 890) {
        scroller()?.scrollTo(0, 0);
        document.querySelector('[data-do="campBack"]')?.focus({ preventScroll: true });
      }
      return;
    case 'campBack':
      viewingCampaign = false;
      show('selectCampaign:' + selectedCampaignId);
      return;
    case 'newAudience':
      openAudienceForm(null);
      return;
    case 'editAudience':
      if (audienceById(p1)) openAudienceForm(audienceById(p1));
      return;
    case 'newCampaign':
      openCampaignForm(null);
      return;
    case 'editCampaign':
      if (campaignById(p1)) openCampaignForm(campaignById(p1));
      return;
    case 'campaignStatus': {
      const camp = campaignById(p1);
      if (!camp) return;
      await sendCommand('campaign_save', { id: camp.id, version: camp.version, status: p2 },
        p2 === 'paused' ? 'Campaign paused (owner hold set).' : 'Campaign set to ' + p2 + '.');
      return;
    }
    case 'cancelCampaign': {
      const camp = campaignById(p1);
      if (!camp) return;
      openDialog('Cancel campaign?',
        '<p>Cancelling <strong>' + esc(camp.name) + '</strong> is permanent. Its schedules can no longer be edited or resumed.</p>' +
        '<div class="error" role="alert" id="formError"></div>' +
        '<div class="ft">' + act('closeDialog', 'Keep campaign', 'btn') + act('confirmCancelCampaign:' + camp.id + ':' + camp.version, 'Cancel campaign', 'btn pri') + '</div>'
      );
      return;
    }
    case 'confirmCancelCampaign':
      await sendCommand('campaign_save', { id: p1, version: Number(p2), status: 'cancelled' }, 'Campaign cancelled.');
      return;
    case 'planStatus':
      await sendCommand('plan_save', { id: p1, version: Number(p2), status: p3 },
        p3 === 'paused' ? 'Schedule paused (owner hold set).' : 'Schedule resumed.');
      return;
    case 'cancelPlan':
      openDialog('Cancel individual schedule?',
        '<p>Cancelling this contact’s outreach schedule is permanent.</p>' +
        '<div class="error" role="alert" id="formError"></div>' +
        '<div class="ft">' + act('closeDialog', 'Keep schedule', 'btn') + act('confirmCancelPlan:' + p1 + ':' + p2, 'Cancel schedule', 'btn pri') + '</div>'
      );
      return;
    case 'confirmCancelPlan':
      await sendCommand('plan_save', { id: p1, version: Number(p2), status: 'cancelled' }, 'Schedule cancelled.');
      return;
    case 'viewHistory':
      await openHistoryDialog(p1, p2);
      return;

    // Pipeline controls
    case 'pipeKind':
      pipelineKind = RECORD_KINDS[Number(p1)]?.[0] || 'deal';
      pipelineStage = '__all__';
      selectedRecordId = null;
      show(action);
      return;
    case 'pipeStage':
      pipelineStage = p1 === '__all__' || p1 === '__none__' ? p1 : decodeURIComponent(p1);
      show(action);
      return;
    case 'newRecord':
      openRecordForm(null, p1 || pipelineKind, '');
      return;
    case 'newChildRecord':
      openRecordForm(null, 'task', p1);
      return;
    case 'editRecord':
      if (recordById(p1)) openRecordForm(recordById(p1));
      return;

    // Activity
    case 'eventDetail':
      openEventDetailDialog(p1);
      return;

    // Settings controls
    case 'setTab':
      settingsTab = Number(p1);
      show(action);
      if (settingsTab === 1) loadUnipileAccounts(false);
      return;
    case 'refreshUnipileAccounts':
      await loadUnipileAccounts(true);
      return;
    case 'unipileConnect': {
      const s = senderById(p1);
      if (s) openUnipileConnectModal(s);
      return;
    }
    case 'unipileImport': {
      const s = senderById(p1);
      if (s) openUnipileImportModal(s);
      return;
    }
    case 'unipileEnable': {
      const s = senderById(p1);
      if (s) openUnipileToggleModal(s, true);
      return;
    }
    case 'unipileDisable': {
      const s = senderById(p1);
      if (s) openUnipileToggleModal(s, false);
      return;
    }
    case 'confirmUnipileToggle': {
      const s = senderById(p1);
      const nextEnabled = p3 === 'true';
      if (!s) return;
      if (nextEnabled && !unipileCanEnable(s)) {
        if ($('formError')) $('formError').textContent = 'Sender readiness no longer permits enabling. Refresh and verify readiness.';
        else notify('Sender readiness no longer permits enabling.', true);
        return;
      }
      await sendCommand('sender_save', { id: s.id, version: Number(p2), enabled: nextEnabled },
        nextEnabled
          ? (isProspectOutreachEnabled()
              ? 'Unipile sender enabled for live delivery.'
              : 'Unipile sender enabled for restricted live test (approved test recipients only).')
          : 'Unipile sender disabled.');
      return;
    }
    case 'unipileReconnect': {
      const s = senderById(p1);
      if (s) openUnipileReconnectModal(s);
      return;
    }
    case 'refreshHostedAuthStatus':
      if (busy) return notify('Still updating this account. Try again in a moment.');
      await refreshHostedAuthStatus(p1);
      return;
    case 'unipileSync': {
      const s = senderById(p1);
      if (!s) return;
      await sendCommand('unipile_account_sync', { sender_id: s.id },
        r => 'Synced ' + s.name + ' · Status: ' + humanize(r?.status || 'ok'),
        () => { unipileErrors.delete(s.id); },
        {
          onError: err => {
            unipileErrors.set(s.id, { action: 'Sync', message: err.message, at: new Date().toISOString() });
            render();
          }
        });
      return;
    }
    case 'unipileDisconnect': {
      const s = senderById(p1);
      if (s) openUnipileDisconnectModal(s);
      return;
    }
    case 'unipileInspect':
      await openUnipileInspectModal(p1);
      return;
    case 'dismissUnipileErr':
      unipileErrors.delete(p1);
      render();
      return;
    case 'copyHostedUrl':
      if (activeHostedSession?.url && navigator.clipboard?.writeText) {
        try {
          await navigator.clipboard.writeText(activeHostedSession.url);
          notify('Hosted Auth URL copied');
        } catch {
          notify('Could not copy URL; select and copy it manually.', true);
        }
      }
      return;
    case 'selectAgent':
      selectedAgentId = p1;
      show(action);
      return;
    case 'togglePerm': {
      const ag = agentById(selectedAgentId);
      if (ag) openPolicyConfirm({ kind: 'toggle', field: p1, value: !ag[p1] });
      return;
    }
    case 'selectAutonomyMode': {
      if (p1 === 'review' || p1 === 'campaign' || p1 === 'autonomous') {
        openPolicyConfirm({ kind: 'autonomy_mode', value: p1 });
      }
      return;
    }
    case 'toggleBlockMessaging': {
      const ag = agentById(selectedAgentId);
      if (ag) openPolicyConfirm({ kind: 'block_messaging', value: ag.send_mode !== 'deny' });
      return;
    }
    case 'applyPolicy':
      if (!pendingPolicy) return;
      {
        const { payload, toastText } = pendingPolicy;
        await sendCommand('agent_set', payload, toastText || 'Client permissions updated.', () => {
          pendingPolicy = null;
        });
      }
      return;
    case 'toggleGrant': {
      const active = p3 === 'true';
      const adm = agentById(p1)?.name || 'Client';
      const tgt = agentById(p2)?.name || 'Client';
      await sendCommand('delegation_set', { admin_id: p1, agent_id: p2, active },
        active ? 'Delegated ' + tgt + ' to ' + adm + '.' : 'Revoked delegation of ' + tgt + ' from ' + adm + '.');
      return;
    }
    case 'connectMailbox':
      if (!mailboxSetup || mailboxSetup !== S?.workspace_id) return;
      openDialog('Connect email mailbox',
        '<form id="mailboxForm"><label>Mailbox name<input name="name" required maxlength="96"></label>' +
        '<label>Email address<input name="address" type="email" required maxlength="320" autocomplete="off"></label>' +
        '<p>Use the exact email you will verify with your provider. This creates a disabled sender. You can disconnect it in Settings.</p>' +
        '<div id="formError" role="alert"></div><button class="btn pri" type="submit">Continue</button></form>');
      return;
    case 'newSender':
      openSenderForm(null);
      return;
    case 'editSender':
      if (senderById(p1)) openSenderForm(senderById(p1));
      return;
    case 'newGoal':
      openGoalForm(null, p1 || '');
      return;
    case 'editGoal':
      if (goalById(p1)) openGoalForm(goalById(p1));
      return;
    case 'goalStatus': {
      const g = goalById(p1);
      if (g) await sendCommand('goal_save', { id: g.id, version: g.version, status: p2 }, p2 === 'paused' ? 'Goal paused · Permissions unchanged.' : 'Goal resumed.');
      return;
    }
    case 'closeGoal': {
      const g = goalById(p1);
      if (!g) return;
      openDialog('Close goal?',
        '<p><strong>' + esc(g.title) + '</strong></p><p>Closing updates the goal’s status only. Client access permissions stay unchanged.</p>' +
        '<div class="error" role="alert" id="formError"></div>' +
        '<div class="ft">' + act('closeDialog', 'Cancel', 'btn') + act('confirmCloseGoal:' + g.id + ':' + g.version, 'Close goal', 'btn pri') + '</div>'
      );
      return;
    }
    case 'confirmCloseGoal':
      await sendCommand('goal_save', { id: p1, version: Number(p2), status: 'closed' }, 'Goal closed.');
      return;

    // Outreach oversight controls (only active when S.outreach is present)
    case 'goOutreachSettings':
      if (!outreachState()) return;
      closeDialog();
      moveTo('Settings', true);
      settingsTab = 3;
      arrive(0);
      return;
    case 'grantScope':
      grantFilter = p1 === '1' ? 'all' : 'active';
      show(action);
      return;
    case 'newGrant':
      openGrantForm(null);
      return;
    case 'editGrant': {
      const g = outreachGrantById(p1);
      if (g) openGrantForm(g);
      return;
    }
    case 'revokeGrant': {
      const g = outreachGrantById(p1);
      if (g) openGrantRevokeModal(g);
      return;
    }
    case 'openNewsletterAuthorize': {
      const ed = outreachEditionById(p1);
      if (ed) openNewsletterAuthorizeModal(ed, true);
      return;
    }
    case 'openNewsletterReject': {
      const ed = outreachEditionById(p1);
      if (ed) openNewsletterAuthorizeModal(ed, false);
      return;
    }
    case 'copyInviteLink': {
      const inv = outreachInvitationById(p1);
      if (inv?.linkedin_url) await copyTextToClipboard(inv.linkedin_url, 'LinkedIn profile link');
      else notify('No valid LinkedIn profile URL to copy.', true);
      return;
    }
    case 'copyInviteDraft': {
      const inv = outreachInvitationById(p1);
      if (!inv) return;
      const text = inviteDraftOverrides.has(inv.id) ? inviteDraftOverrides.get(inv.id) : inv.note_draft;
      await copyTextToClipboard(text, 'LinkedIn draft note');
      return;
    }
    case 'copyInviteMessage': {
      const inv = outreachInvitationById(p1);
      if (inv?.message_draft) await copyTextToClipboard(inv.message_draft, 'LinkedIn message draft');
      else notify('No message draft to copy.', true);
      return;
    }
    case 'resetInviteDraft':
      inviteDraftOverrides.delete(p1);
      render();
      return;
    case 'openInviteRecord': {
      const inv = outreachInvitationById(p1);
      if (inv && (p2 === 'sent' || p2 === 'cancelled')) openInviteRecordModal(inv, p2);
      return;
    }
  }
}

// ---------- Form Submissions ----------

document.addEventListener('submit', async e => {
  const f = e.target;
  if (f.id === 'emailLogin') {
    e.preventDefault();
    const submit = f.querySelector('button');
    if (submit.disabled) return;
    submit.disabled = $('useToken').disabled = true;
    try {
      const signup = $('signupFields').hidden ? undefined : {name: $('companyName').value.trim(), kind: $('signupKind').value};
      const resp = await loginRequest('request', {email: $('emailAddress').value.trim(), signup});
      if (!resp.ok) throw Error();
      showAccess('sent');
    } catch {
      $('accessError').textContent = 'Could not request a link. Try again.';
    } finally {
      submit.disabled = $('useToken').disabled = false;
    }
    return;
  }
  if (f.id === 'login') {
    e.preventDefault();
    token = $('token').value.trim();
    if (!token) { $('accessError').textContent = 'Paste your workspace owner token.'; return; }
    $('accessError').textContent = '';
    await refresh(false);
    return;
  }
  e.preventDefault();
  const fd = new FormData(f);

  if (f.id === 'linkAgent' || f.id === 'senderDomain') {
    try {
      await tenantCall(f.id === 'linkAgent' ? 'agent_link' : 'sender_save_domain', Object.fromEntries(fd));
      if (f.id === 'linkAgent') await showAgentAccess();
      else await showSenderSetup();
    } catch (err) { if ($('formError')) $('formError').textContent = err.message; }
    return;
  }
  if (f.id === 'revisionForm') {
    const feedback = String(fd.get('feedback') || '').trim();
    if (!feedback) { $('formError').textContent = 'Add clear revision notes.'; return; }
    const payload = { kind: f.dataset.kind, id: f.dataset.id, feedback };
    if (f.dataset.version) payload.version = Number(f.dataset.version);
    await runMutation('/api/console/revision', payload, 'Changes requested · Feedback recorded for MCP clients.', () => { openKey = null; });
    return;
  }

  if (f.id === 'contactForm') {
    const name = String(fd.get('name') || '').trim();
    const email = String(fd.get('email') || '').trim();
    const company = String(fd.get('company') || '').trim();
    const notes = String(fd.get('notes') || '');
    if (!name) { $('formError').textContent = 'Enter a name.'; return; }
    const editing = !!f.dataset.id;
    let args;
    if (editing) {
      const existing = contactById(f.dataset.id);
      if (!existing || existing.version !== Number(f.dataset.version)) {
        $('formError').textContent = 'This contact is no longer loaded or changed while editing. Refresh and reopen before saving.';
        return;
      }
      args = { id: existing.id, version: existing.version };
      if (name !== existing.name) args.name = name;
      if ((email || !emailMissing(existing)) && email.toLowerCase() !== String(existing.email || '').toLowerCase()) args.email = email;
      if (company !== (existing.company || '')) args.company = company;
      if (notes !== (existing.notes || '')) args.notes = notes;
      const suppressed = fd.has('suppressed');
      if (suppressed !== Boolean(existing.suppressed)) args.suppressed = suppressed;
      if (Object.keys(args).length === 2) { closeDialog(); return; }
    } else {
      args = { name, email, company, notes };
    }
    await sendCommand(editing ? 'contact_update' : 'contact_create', args,
      editing ? 'Contact updated.' : 'Person added.',
      res => {
        if (!editing && res?.id) {
          selectedPersonId = res.id;
          viewingPerson = true;
          peopleFilter = '';
        }
      });
    return;
  }

  if (f.id === 'addressForm') {
    const address = String(fd.get('address') || '').trim();
    if (!address) { $('formError').textContent = 'Enter an address or handle.'; return; }
    await sendCommand('contact_address_set', {
      contact_id: f.dataset.id,
      version: Number(f.dataset.version),
      channel: String(fd.get('channel') || ''),
      address
    }, 'Channel address saved.');
    return;
  }

  if (f.id === 'consentForm') {
    const topic = String(fd.get('topic') || '').trim();
    const subscribed = fd.get('action') === 'subscribe';
    const evidence = String(fd.get('evidence') || '').trim();
    if (!topic) { $('formError').textContent = 'Enter a topic.'; return; }
    if (subscribed && !evidence) { $('formError').textContent = 'Consent evidence is required to record an opt-in.'; return; }
    await sendCommand('subscription_set', { contact_id: f.dataset.id, topic, subscribed, evidence }, 'Consent updated.');
    return;
  }

  if (f.id === 'replyForm') {
    const body = String(fd.get('body') || '').trim();
    if (!body) { $('formError').textContent = 'Enter a simulated reply.'; return; }
    await sendCommand('inbound_record', { contact_id: f.dataset.id, body }, 'Simulated reply recorded.');
    return;
  }

  if (f.id === 'memoryForm') {
    const text = String(fd.get('text') || '').trim();
    const source = String(fd.get('source') || '').trim();
    const category = String(fd.get('category') || '').trim();
    if (!text || !source || !category) { $('formError').textContent = 'Fill in category, observation and source.'; return; }
    await sendCommand('memory_add', { contact_id: f.dataset.id, category, text, source }, 'Note recorded.');
    return;
  }

  if (f.id === 'audienceForm') {
    const name = String(fd.get('name') || '').trim();
    if (!name) { $('formError').textContent = 'Enter an audience name.'; return; }
    const editing = !!f.dataset.id;
    let args;
    if (editing) {
      const existing = audienceById(f.dataset.id);
      if (!existing || existing.version !== Number(f.dataset.version)) {
        $('formError').textContent = 'This audience is no longer loaded or changed while editing. Refresh and reopen before saving.';
        return;
      }
      const shownIds = new Set([...f.querySelectorAll('input[name="contacts"]')].map(el => el.value));
      const preserved = (existing.contact_ids || []).filter(id => !shownIds.has(id));
      const nextContacts = [...new Set([...preserved, ...fd.getAll('contacts').map(String)])];
      args = { id: existing.id, version: existing.version };
      if (name !== existing.name) args.name = name;
      if (!sameIdSet(nextContacts, existing.contact_ids || [])) args.contact_ids = nextContacts;
      if (Object.keys(args).length === 2) { closeDialog(); return; }
    } else {
      args = { name, contact_ids: fd.getAll('contacts').map(String) };
    }
    await sendCommand('audience_save', args, editing ? 'Audience updated.' : 'Audience created.');
    return;
  }

  if (f.id === 'campaignForm') {
    const name = String(fd.get('name') || '').trim();
    if (!name) { $('formError').textContent = 'Enter a campaign name.'; return; }
    const brief = String(fd.get('brief') || '');
    const editing = !!f.dataset.id;
    let args;
    if (editing) {
      const existing = campaignById(f.dataset.id);
      if (!existing || existing.version !== Number(f.dataset.version)) {
        $('formError').textContent = 'This campaign is no longer loaded or changed while editing. Refresh and reopen before saving.';
        return;
      }
      args = { id: existing.id, version: existing.version };
      if (name !== existing.name) args.name = name;
      if (brief !== (existing.brief || '')) args.brief = brief;
      if (Object.keys(args).length === 2) { closeDialog(); return; }
    } else {
      args = { name, audience_id: String(fd.get('audience_id') || ''), brief, status: String(fd.get('status') || 'draft') };
    }
    await sendCommand('campaign_save', args, editing ? 'Campaign updated.' : 'Campaign created.', res => {
      if (!editing && res?.id) {
        campaignTab = 0;
        selectedCampaignId = res.id;
        viewingCampaign = true;
      }
    });
    return;
  }

  if (f.id === 'recordForm') {
    const title = String(fd.get('title') || '').trim();
    if (!title) { $('formError').textContent = 'Enter a title.'; return; }
    let properties;
    try {
      properties = JSON.parse(String(fd.get('properties') || '').trim() || '{}');
      if (!properties || typeof properties !== 'object' || Array.isArray(properties)) throw Error();
    } catch {
      $('formError').textContent = 'Properties must be a JSON object such as {"amount": 25000, "currency": "USD"}.';
      return;
    }
    const editing = !!f.dataset.id;
    const parent_id = String(fd.get('parent_id') || '') || null;
    const stage = String(fd.get('stage') || '').trim();
    const notes = String(fd.get('notes') || '');
    let args;
    if (editing) {
      const existing = recordById(f.dataset.id);
      if (!existing || existing.version !== Number(f.dataset.version)) {
        $('formError').textContent = 'This record is no longer loaded or changed while editing. Refresh and reopen before saving.';
        return;
      }
      const parentOptions = [...(f.elements.parent_id?.options || [])].map(o => o.value);
      if (existing.parent_id && !parentOptions.includes(existing.parent_id)) {
        $('formError').textContent = 'Existing parent link is missing from this form. Refresh and reopen before saving.';
        return;
      }
      const shownIds = new Set([...f.querySelectorAll('input[name="contacts"]')].map(el => el.value));
      const preserved = (existing.contact_ids || []).filter(id => !shownIds.has(id));
      const nextContacts = [...new Set([...preserved, ...fd.getAll('contacts').map(String)])];
      args = { id: existing.id, version: existing.version };
      if (title !== existing.title) args.title = title;
      if (stage !== (existing.stage || '')) args.stage = stage;
      if (notes !== (existing.notes || '')) args.notes = notes;
      if (parent_id !== (existing.parent_id || null)) args.parent_id = parent_id;
      if (!sameIdSet(nextContacts, existing.contact_ids || [])) args.contact_ids = nextContacts;
      if (stableJson(properties) !== stableJson(existing.properties || {})) args.properties = properties;
      if (Object.keys(args).length === 2) { closeDialog(); return; }
    } else {
      const contact_ids = fd.getAll('contacts').map(String);
      args = { kind: String(fd.get('kind') || 'deal'), title, stage, notes, parent_id, contact_ids, properties };
      if (!parent_id) delete args.parent_id;
    }
    await sendCommand('record_save', args, editing ? 'Record updated.' : 'Record created.', res => {
      if (!editing && res?.id) {
        pipelineKind = res.kind || pipelineKind;
        if (selectedRecordId && parent_id === selectedRecordId) return;
      }
    });
    return;
  }

  if (f.id === 'mailboxForm') {
    const workspace = S?.workspace_id;
    if (!workspace || mailboxSetup !== workspace) return;
    const result = await sendCommand('sender_save', {
      name: String(fd.get('name')).trim(), address: String(fd.get('address')).trim(),
      channel: 'email', provider: 'unipile', enabled: false, credential_ref: 'env:UNIPILE_SELF_SERVICE'
    }, 'Mailbox added. Complete provider sign-in to connect.');
    if (workspace !== S?.workspace_id || !result?.id) return;
    const sender = senderById(result.id);
    if (sender) openUnipileConnectModal(sender);
    return;
  }

  if (f.id === 'senderForm') {
    const name = String(fd.get('name') || '').trim();
    const address = String(fd.get('address') || '').trim();
    const provider = String(fd.get('provider') || 'simulation');
    const cred = String(fd.get('credential_ref') || '').trim();
    const dailyRaw = String(fd.get('daily_limit') ?? '').trim();
    const dailyLimit = Number(dailyRaw);
    if (!name || !address) { $('formError').textContent = 'Enter an account name and address.'; return; }
    if (!Number.isInteger(dailyLimit) || dailyLimit < 0 || dailyLimit > 1000) {
      $('formError').textContent = 'Daily limit must be a whole number between 0 and 1000.';
      return;
    }
    if (cred) {
      if (provider === 'unipile') {
        const forbidden = ['_API_KEY', '_DSN', '_WEBHOOK_SECRET', '_NOTIFY_URL'].some(suf => cred.endsWith(suf));
        if (!/^env:UNIPILE_[A-Z0-9][A-Z0-9_]{0,79}$/.test(cred) || forbidden) {
          $('formError').textContent = 'Credential ref must look like env:UNIPILE_<ALIAS> (without _API_KEY, _DSN, _WEBHOOK_SECRET, or _NOTIFY_URL). Never paste a secret.';
          return;
        }
      } else if (!/^env:[A-Z][A-Z0-9_]{0,99}$/.test(cred)) {
        $('formError').textContent = 'Credential ref must look like env:UNIPILE_<ALIAS>. Never paste a secret.';
        return;
      }
    }
    const editing = !!f.dataset.id;
    let args;
    if (editing) {
      const existing = senderById(f.dataset.id);
      if (!existing || existing.version !== Number(f.dataset.version)) {
        $('formError').textContent = 'This sender account is no longer loaded or changed while editing. Refresh and reopen before saving.';
        return;
      }
      if (existing.credential_ref && !cred) {
        $('formError').textContent = 'Existing credential_ref cannot be cleared here. Keep it or enter a replacement env:VAR_NAME.';
        return;
      }
      const identityChanged =
        address !== existing.address ||
        provider !== existing.provider ||
        (cred && cred !== (existing.credential_ref || ''));
      let nextEnabled;
      if (provider === 'unipile') {
        const wantEnabled = fd.has('enabled');
        if (wantEnabled) {
          if (existing.provider !== 'unipile' || identityChanged) {
            $('formError').textContent = 'Save sender identity or credential changes while disabled first, then verify Unipile Hosted Auth readiness before enabling.';
            return;
          }
          if (!existing.enabled && !unipileCanEnable(existing)) {
            $('formError').textContent = 'This Unipile sender cannot be enabled until live_providers_disabled is cleared, credentials are allowlisted, and the account is ready.';
            return;
          }
        }
        nextEnabled = wantEnabled;
      } else {
        nextEnabled = fd.has('enabled');
      }
      args = { id: existing.id, version: existing.version };
      if (dailyLimit !== existing.daily_limit) args.daily_limit = dailyLimit;
      if (name !== existing.name) args.name = name;
      if (address !== existing.address) args.address = address;
      if (provider !== existing.provider) args.provider = provider;
      if (cred && cred !== (existing.credential_ref || '')) args.credential_ref = cred;
      if (nextEnabled !== Boolean(existing.enabled)) args.enabled = nextEnabled;
      if (Object.keys(args).length === 2) { closeDialog(); return; }
    } else {
      args = { name, channel: String(fd.get('channel') || 'email'), address, provider, daily_limit: dailyLimit, enabled: provider === 'unipile' ? false : fd.has('enabled') };
      if (cred) args.credential_ref = cred;
    }
    await sendCommand('sender_save', args, editing ? 'Sender account updated.' : 'Sender account added.');
    return;
  }

  if (f.id === 'unipileConnectForm') {
    const senderId = f.dataset.id;
    const s = senderById(senderId);
    if (!s) return;
    const args = { sender_id: senderId };
    const ttl = Number(fd.get('ttl_minutes'));
    if (Number.isInteger(ttl) && ttl > 0) args.ttl_minutes = ttl;
    const provChoice = String(fd.get('provider_choice') || '').trim();
    if (provChoice) args.providers = provChoice.split(',').filter(Boolean);
    await sendCommand('unipile_connect_start', args, 'Hosted Auth link created.', (res, disableUntilSettled) => {
      unipileErrors.delete(senderId);
      disableUntilSettled(openHostedAuthResultModal(s, res));
    }, {
      keepDialog: true,
      onError: err => {
        unipileErrors.set(senderId, { action: 'Connect', message: err.message, at: new Date().toISOString() });
        render();
      }
    });
    return;
  }

  if (f.id === 'unipileReconnectForm') {
    const senderId = f.dataset.id;
    const s = senderById(senderId);
    if (!s) return;
    const args = { sender_id: senderId };
    const ttl = Number(fd.get('ttl_minutes'));
    if (Number.isInteger(ttl) && ttl > 0) args.ttl_minutes = ttl;
    await sendCommand('unipile_reconnect_start', args, 'Hosted Auth reconnect link created.', (res, disableUntilSettled) => {
      unipileErrors.delete(senderId);
      disableUntilSettled(openHostedAuthResultModal(s, res));
    }, {
      keepDialog: true,
      onError: err => {
        unipileErrors.set(senderId, { action: 'Reconnect', message: err.message, at: new Date().toISOString() });
        render();
      }
    });
    return;
  }

  if (f.id === 'unipileImportForm') {
    const senderId = f.dataset.id;
    const s = senderById(senderId);
    if (!s) return;
    await sendCommand('unipile_account_import', { sender_id: senderId },
      r => 'Imported existing Unipile account · Status: ' + humanize(r?.status || r?.account?.status || 'ok'),
      () => { unipileErrors.delete(senderId); },
      {
        onError: err => {
          unipileErrors.set(senderId, { action: 'Import', message: err.message, at: new Date().toISOString() });
          render();
        }
      });
    return;
  }

  if (f.id === 'unipileDisconnectForm') {
    const senderId = f.dataset.id;
    const revokeRemote = fd.has('revoke_remote');
    const revokeProviderSession = revokeRemote && fd.has('revoke_provider_session');
    await sendCommand('unipile_account_disconnect', {
      sender_id: senderId,
      revoke_remote: revokeRemote,
      revoke_provider_session: revokeProviderSession
    }, revokeRemote ? 'Unipile account disconnected and revoked.' : 'Unipile account disconnected locally.', () => {
      unipileErrors.delete(senderId);
    }, {
      onError: err => {
        unipileErrors.set(senderId, { action: 'Disconnect', message: err.message, at: new Date().toISOString() });
        render();
      }
    });
    return;
  }

  if (f.id === 'goalForm') {
    const title = String(fd.get('title') || '').trim();
    if (!title) { $('formError').textContent = 'Enter a goal title.'; return; }
    const notes = String(fd.get('notes') || '');
    const editing = !!f.dataset.id;
    let args;
    if (editing) {
      const existing = goalById(f.dataset.id);
      if (!existing || existing.version !== Number(f.dataset.version)) {
        $('formError').textContent = 'This goal is no longer loaded or changed while editing. Refresh and reopen before saving.';
        return;
      }
      args = { id: existing.id, version: existing.version };
      if (title !== existing.title) args.title = title;
      if (notes !== (existing.notes || '')) args.notes = notes;
      if (Object.keys(args).length === 2) { closeDialog(); return; }
    } else {
      args = { actor_id: String(fd.get('actor_id') || ''), title, notes };
    }
    await sendCommand('goal_save', args, editing ? 'Goal updated.' : 'Goal created.');
    return;
  }

  if (f.id === 'grantForm') {
    const editing = !!f.dataset.id;
    const maxNewPerDay = Number(String(fd.get('max_new_contacts_per_day') ?? '').trim());
    const maxTouches = Number(String(fd.get('max_touches') ?? '').trim());
    const totalBudget = Number(String(fd.get('total_budget') ?? '').trim());
    const expiresRaw = String(fd.get('expires_at') || '').trim();
    if (!Number.isInteger(maxNewPerDay) || maxNewPerDay < 1 || maxNewPerDay > 1000) {
      $('formError').textContent = 'Max new contacts/day must be a whole number between 1 and 1000.';
      return;
    }
    if (!Number.isInteger(maxTouches) || maxTouches < 1 || maxTouches > 50) {
      $('formError').textContent = 'Max touches must be a whole number between 1 and 50.';
      return;
    }
    if (!Number.isInteger(totalBudget) || totalBudget < 1 || totalBudget > 100000) {
      $('formError').textContent = 'Total budget must be a whole number between 1 and 100000.';
      return;
    }
    const parsedExpiry = new Date(expiresRaw);
    if (!expiresRaw || !Number.isFinite(parsedExpiry.valueOf())) {
      $('formError').textContent = 'Enter a valid expiry date and time.';
      return;
    }
    if (editing) {
      const existing = outreachGrantById(f.dataset.id);
      if (!existing || existing.version === null || (f.dataset.version !== '' && existing.version !== Number(f.dataset.version))) {
        $('formError').textContent = 'This grant changed while editing. Refresh and reopen before saving.';
        return;
      }
      const args = buildGrantSaveArgs({
        expires_at: parsedExpiry.toISOString(),
        max_new_contacts_per_day: maxNewPerDay,
        max_touches: maxTouches,
        total_budget: totalBudget
      }, existing);
      await sendCommand('grant_save', args, 'Outreach grant updated.');
      return;
    }

    const agentId = String(fd.get('agent_id') || '').trim();
    const campaignId = String(fd.get('campaign_id') || '').trim();
    const audienceVersionRaw = String(fd.get('audience_version') ?? '').trim();
    const linkedAudId = outreachCampaignById(campaignId)?.audience_id || $('grantAudience')?.value || '';
    const audienceVersion = audienceVersionRaw !== ''
      ? Number(audienceVersionRaw)
      : (outreachAudienceById(linkedAudId)?.version ?? NaN);
    const senderId = String(fd.get('sender_id') || '').trim();
    const channel = String(fd.get('channel') || '').trim();
    const scopeRaw = String(fd.get('scope') || 'campaign').trim().toLowerCase();
    const scope = scopeRaw === 'standing' ? 'standing' : 'campaign';
    if (!agentId || !campaignId || !senderId) {
      $('formError').textContent = 'Select one client, campaign and sender.';
      return;
    }
    if (scope === 'standing' && !agentCanUseStandingGrants(agentById(agentId))) {
      $('formError').textContent = 'Standing grants require the selected client to be enabled and in Autonomous mode.';
      return;
    }
    if (!Number.isInteger(audienceVersion) || audienceVersion < 1) {
      $('formError').textContent = 'Selected audience version is unavailable. Refresh and try again.';
      return;
    }
    if (channel !== 'email' && channel !== 'linkedin') {
      $('formError').textContent = 'Channel must be email or linkedin.';
      return;
    }
    const args = buildGrantSaveArgs({
      agent_id: agentId,
      campaign_id: campaignId,
      audience_version: audienceVersion,
      sender_id: senderId,
      channel,
      scope,
      expires_at: parsedExpiry.toISOString(),
      max_new_contacts_per_day: maxNewPerDay,
      max_touches: maxTouches,
      total_budget: totalBudget
    }, null);
    await sendCommand('grant_save', args, scope === 'standing' ? 'Standing outreach grant created.' : 'Outreach grant created.');
    return;
  }

  if (f.id === 'grantRevokeForm') {
    const grant = outreachGrantById(f.dataset.id);
    if (!grant || grant.version === null) {
      $('formError').textContent = 'This grant is no longer loaded. Refresh and try again.';
      return;
    }
    const args = buildGrantRevokeArgs(grant);
    await sendCommand('grant_revoke', args, 'Outreach grant revoked.');
    return;
  }

  if (f.id === 'newsletterAuthorizeForm') {
    const approve = f.dataset.approve !== 'false';
    if (approve && !fd.has('confirm_authorize')) {
      $('formError').textContent = 'Check the confirmation box before authorizing this newsletter edition.';
      return;
    }
    const edition = outreachEditionById(f.dataset.id);
    if (!edition) {
      $('formError').textContent = 'This newsletter edition is no longer loaded. Refresh and try again.';
      return;
    }
    if (!edition.content_sha256) {
      $('formError').textContent = 'Edition content digest is missing. Refresh and try again.';
      return;
    }
    const args = buildNewsletterAuthorizeArgs(edition, approve);
    await sendCommand('newsletter_authorize', args,
      approve
        ? 'Newsletter edition authorized for ' + edition.recipient_count + ' exact recipient' + (edition.recipient_count === 1 ? '' : 's') + '.'
        : 'Newsletter edition rejected.',
      () => { openKey = null; });
    return;
  }

  if (f.id === 'inviteRecordForm') {
    const inv = outreachInvitationById(f.dataset.id);
    const outcome = f.dataset.outcome;
    if (!inv || inv.version === null || (outcome !== 'sent' && outcome !== 'cancelled')) {
      $('formError').textContent = 'This LinkedIn invitation handoff is no longer loaded. Refresh and try again.';
      return;
    }
    if (outcome === 'sent' && !fd.has('confirm_sent')) {
      $('formError').textContent = 'Confirm that you have already sent this invitation manually on LinkedIn.';
      return;
    }
    const args = buildLinkedinInvitationRecordArgs(inv, outcome);
    await sendCommand('linkedin_invitation_record', args,
      outcome === 'sent' ? 'LinkedIn invitation recorded as sent manually.' : 'LinkedIn invitation handoff cancelled.',
      () => {
        inviteDraftOverrides.delete(inv.id);
        openKey = null;
      });
  }
});

// ---------- Global Event Listeners ----------

document.addEventListener('click', e => {
  const btn = e.target.closest('[data-do]');
  if (btn && !btn.disabled) {
    dispatch(btn.dataset.do);
    return;
  }
  if (e.target === $('pop')) closeDialog();
});

$('pop').addEventListener('close', () => {
  if ($('pop').open) return;
  activeHostedSession = null;
  if (pendingPolicy) {
    pendingPolicy = null;
  }
  if (previousFocus?.isConnected) previousFocus.focus({ preventScroll: true });
});

document.addEventListener('input', e => {
  const el = e.target;
  if (el.id === 'globalSearch') {
    buildSearchRows(el.value);
    return;
  }
  if (el.id === 'peopleSearch') {
    peopleFilter = el.value;
    const listEl = $('peopleList');
    const profEl = $('personProfile');
    if (listEl) listEl.innerHTML = renderPeopleList();
    const list = sortedContacts(peopleFilter);
    if (list.length && !list.some(c => c.id === selectedPersonId)) {
      selectedPersonId = list[0].id;
      if (listEl) listEl.innerHTML = renderPeopleList();
    }
    if (profEl) profEl.innerHTML = list.length ? renderPersonProfile() : '';
    return;
  }
  if (el.id === 'activitySearch') {
    activityQuery = el.value;
    const pos = el.selectionStart;
    render();
    const next = $('activitySearch');
    if (next) { next.focus(); next.setSelectionRange(pos, pos); }
    return;
  }
  if (el.dataset?.inviteDraft) {
    const invId = el.dataset.inviteDraft;
    const val = el.value;
    inviteDraftOverrides.set(invId, val);
    const countEl = document.querySelector('[data-invite-count="' + CSS.escape(invId) + '"]');
    if (countEl) countEl.textContent = val.length + ' / 300 chars';
    const previewEl = document.querySelector('[data-invite-preview="' + CSS.escape(invId) + '"]');
    if (previewEl) previewEl.textContent = val || '(No draft note provided — you may edit a manual note below or send without a note on LinkedIn.)';
    const copyBtn = document.querySelector('[data-do="copyInviteDraft:' + CSS.escape(invId) + '"]');
    if (copyBtn) copyBtn.disabled = !val;
  }
});

document.addEventListener('change', e => {
  const id = e.target.id;
  if (id === 'activityActor') {
    activityActor = e.target.value;
    render();
    $('activityActor')?.focus();
    return;
  }
  if (id === 'activityCategory') {
    activityCategory = e.target.value;
    render();
    $('activityCategory')?.focus();
    return;
  }
  if (id === 'grantAgent' || id === 'grantScopeSelect') {
    syncGrantFormGuidance();
    return;
  }
  if (id === 'grantCampaign') {
    const audEl = $('grantAudience');
    const verEl = $('grantAudienceVersion');
    const spec = grantAudienceOptionsHtml(e.target.value, '', null);
    if (audEl) audEl.innerHTML = spec.html;
    if (verEl) verEl.value = spec.version ?? '';
    return;
  }
  if (id === 'grantAudience') {
    const verEl = $('grantAudienceVersion');
    const opt = e.target.selectedOptions?.[0];
    if (verEl) verEl.value = opt?.dataset?.version ?? '';
    return;
  }
  if (id === 'grantChannel') {
    const senderEl = $('grantSender');
    if (senderEl) senderEl.innerHTML = grantSenderOptionsHtml(e.target.value, '', null);
    syncGrantFormGuidance();
    return;
  }
  if (id === 'confirmNewsletterAuth') {
    const btn = $('newsletterAuthSubmit');
    if (btn) btn.disabled = !e.target.checked;
    return;
  }
  if (id === 'confirmInviteSent') {
    const btn = $('inviteRecordSubmit');
    if (btn) btn.disabled = !e.target.checked;
  }
});

document.addEventListener('keydown', e => {
  if (!S) return;
  const modeRadio = e.target?.closest?.('[role="radio"][data-autonomy-mode]');
  if (modeRadio && !$('pop').open) {
    const group = modeRadio.closest('[role="radiogroup"]');
    const radios = group ? [...group.querySelectorAll('[role="radio"][data-autonomy-mode]')] : [];
    const idx = radios.indexOf(modeRadio);
    if (idx >= 0 && radios.length > 1) {
      let nextIdx = -1;
      if (e.key === 'ArrowRight' || e.key === 'ArrowDown') nextIdx = (idx + 1) % radios.length;
      else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') nextIdx = (idx + radios.length - 1) % radios.length;
      else if (e.key === 'Home') nextIdx = 0;
      else if (e.key === 'End') nextIdx = radios.length - 1;
      if (nextIdx >= 0) {
        e.preventDefault();
        radios.forEach((r, i) => { r.tabIndex = i === nextIdx ? 0 : -1; });
        radios[nextIdx].focus();
        return;
      }
    }
  }
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
    e.preventDefault();
    if (!$('pop').open) dispatch('search');
    return;
  }
  if ($('pop').open && e.target.id === 'globalSearch') {
    const items = [...document.querySelectorAll('#searchResults .result')];
    if (!items.length) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      items[searchIndex]?.classList.remove('kbd-focus');
      searchIndex = (searchIndex + (e.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length;
      items[searchIndex]?.classList.add('kbd-focus');
      items[searchIndex]?.scrollIntoView({ block: 'nearest' });
      return;
    }
    if (e.key === 'Enter') {
      e.preventDefault();
      (items[searchIndex] || items[0])?.click();
      return;
    }
  }
  if (e.key === 'Escape' && !$('pop').open && goBack && !e.target.matches('input,textarea,select')) {
    e.preventDefault();
    dispatch('back');
  }
});

// ---------- Boot ----------

// A link pasted into this tab changes only the fragment. Clear it before
// any asynchronous work, just as on a fresh page load.
function takeFragment() {
  const fragment = location.hash.slice(1);
  if (fragment) history.replaceState(null, '', location.pathname + location.search);
  return fragment;
}

function openLink(fragment) {
  signOut();
  pendingCode = fragment.slice(6);
  if (emailEnabled && /^[a-f0-9]{64}$/.test(pendingCode)) showAccess('confirm');
  else showAccess('email', 'This sign-in link is unavailable. Request a new one.');
}

window.addEventListener('hashchange', () => {
  if (!location.hash.startsWith('#login=')) return;
  const fragment = takeFragment();
  if (cookieSession() && S) return;
  openLink(fragment);
});

(async function boot() {
  const hash = takeFragment();
  const config = await authConfig();
  emailEnabled = config?.enabled === true;
  signupEnabled = emailEnabled && config?.signup === true;
  if (hash.startsWith('login=')) {
    openLink(hash);
  } else {
    token = hash
      ? (hash.startsWith('token=') ? new URLSearchParams(hash).get('token') || '' : hash)
      : (sessionStorage.getItem(STORAGE_KEY) || (config?.signed_in ? Symbol() : ''));
    if (token) refresh(false);
    else {
      signOut('');
      const trial = new URLSearchParams(location.search).get('trial');
      if (signupEnabled && ['direct','agency'].includes(trial)) {
        $('signupKind').value = trial;
        showAccess('signup');
      }
    }
  }
  setInterval(() => {
    if (S && !fetching && !document.hidden && !isEditing()) refresh(true);
  }, 15000);
})();
