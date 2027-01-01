/* Harksome Self-Host Intelligence dialog — bundled after web/app.js.
 * Local-only public edition: operator server-side provider keys only, no credits, no cloud fallback, no outreach. */
(() => {
  'use strict';

  const SVG_NS = 'http://www.w3.org/2000/svg';
  const TABS = [
    { id: 'contact', label: 'Contact' },
    { id: 'prospects', label: 'Prospects & fit' },
    { id: 'ai', label: 'AI' },
    { id: 'settings', label: 'Usage & settings' }
  ];
  const TAB_IDS = new Set(TABS.map(t => t.id));
  const AI_ACTIONS = [
    { id: 'analyze', label: 'Analyze contact', requiresContact: true },
    { id: 'draft', label: 'Draft message (no send)', requiresContact: true },
    { id: 'strategy', label: 'Workspace strategy', requiresContact: false },
    { id: 'campaign', label: 'Campaign ideas', requiresContact: false },
    { id: 'newsletter', label: 'Newsletter plan', requiresContact: false }
  ];
  const RESEARCH_ACTIONS = [
    { id: 'enrich', label: 'Enrich profile', desc: 'Refresh contact facts and public profile context.' },
    { id: 'research', label: 'Research contact', desc: 'Gather deeper context and detect new delta signals.' },
    { id: 'watch', label: 'Weekly watch', desc: 'Check weekly for profile changes and new signals (1–30 runs).' }
  ];
  const LINKEDIN_KINDS = [
    { id: 'posts', label: 'Posts' },
    { id: 'comments', label: 'Comments' },
    { id: 'reactions', label: 'Reactions' }
  ];
  const AI_ACTION_IDS = new Set(AI_ACTIONS.map(a => a.id));
  const ICON_PATHS = {
    refresh: 'M20 5v6h-6M4 19v-6h6M4 9a8.5 8.5 0 0 1 16 1M20 15a8.5 8.5 0 0 1-16-1',
    external: 'M14 5h5v5M10 14L19 5M19 14v5H5V5h5',
    copy: 'M9 9h10v11H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1',
    shield: 'M12 2l8 3v6c0 5-4 9-8 11-4-2-8-6-8-11V5zM9 12l2 2 4-4'
  };

  let dialogGeneration = 0;
  let activeSession = null;
  let pollTimer = null;
  let popCloseBound = false;

  // ---------- Host-app bridges (safe when bundled after app.js or isolated in tests) ----------

  function getS() {
    try { if (typeof S !== 'undefined') return S; } catch {}
    return globalThis.S || null;
  }

  function getToken() {
    try { if (typeof token !== 'undefined') return token; } catch {}
    return globalThis.token;
  }

  function getSelectedWorkspace() {
    try { if (typeof selectedWorkspace !== 'undefined' && selectedWorkspace) return selectedWorkspace; } catch {}
    return getS()?.workspace_id || globalThis.selectedWorkspace || '';
  }

  function getCurrentPage() {
    try { if (typeof page !== 'undefined') return page; } catch {}
    return globalThis.page || '';
  }

  function getSelectedPersonId() {
    try { if (typeof selectedPersonId !== 'undefined') return selectedPersonId; } catch {}
    return globalThis.selectedPersonId || '';
  }

  function getExtraContact(id) {
    try { if (typeof extraContacts !== 'undefined' && extraContacts instanceof Map) return extraContacts.get(id)?.contact || null; } catch {}
    return null;
  }

  function hostContactById(id) {
    if (!id) return null;
    try { if (typeof contactById === 'function') return contactById(id); } catch {}
    const snap = getS();
    const list = Array.isArray(snap?.contacts) ? snap.contacts : [];
    return list.find(c => c && c.id === id) || getExtraContact(id) || null;
  }

  function hostContacts() {
    const snap = getS();
    return Array.isArray(snap?.contacts) ? snap.contacts.filter(c => c && c.id) : [];
  }

  function callApiFetch(path, body, useKey) {
    if (typeof apiFetch === 'function') return apiFetch(path, body, useKey);
    if (typeof globalThis.apiFetch === 'function') return globalThis.apiFetch(path, body, useKey);
    return Promise.reject(new Error('API client is not available.'));
  }

  function hostNotify(text, failed = false) {
    try {
      if (typeof notify === 'function') { notify(text, failed); return; }
      if (typeof globalThis.notify === 'function') { globalThis.notify(text, failed); return; }
    } catch {}
  }

  function hostCloseDialog() {
    try {
      if (typeof closeDialog === 'function') { closeDialog(); return; }
      if (typeof globalThis.closeDialog === 'function') { globalThis.closeDialog(); return; }
    } catch {}
    const box = document.getElementById('pop');
    if (box && box.open) box.close();
  }

  function hostOpenDialog(titleText, bodyHtml) {
    if (typeof openDialog === 'function') {
      openDialog(titleText, bodyHtml);
      return;
    }
    if (typeof globalThis.openDialog === 'function') {
      globalThis.openDialog(titleText, bodyHtml);
      return;
    }
    const box = document.getElementById('pop');
    if (!box) throw new Error('Dialog element #pop is missing.');
    box.replaceChildren();
    const modal = el('div', { cls: 'modal' },
      el('div', { cls: 'line' },
        el('h2', { id: 'dt', cls: 'grow', text: titleText }),
        el('button', {
          type: 'button',
          cls: 'btn',
          attrs: { 'aria-label': 'Close', 'data-do': 'closeDialog' },
          text: 'Close',
          on: { click: () => hostCloseDialog() }
        })
      ),
      el('div', { id: 'intelRoot', cls: 'intel-root', attrs: { 'data-intel-dialog': '' } })
    );
    box.appendChild(modal);
    if (!box.open && typeof box.showModal === 'function') box.showModal();
  }

  function copySafeText(text, label) {
    if (typeof copyTextToClipboard === 'function') return copyTextToClipboard(text, label);
    if (navigator.clipboard?.writeText) {
      return navigator.clipboard.writeText(String(text ?? '')).then(() => {
        hostNotify(label + ' copied');
        return true;
      }).catch(() => false);
    }
    return Promise.resolve(false);
  }

  // ---------- Pure helpers & safety ----------

  function makeUuid() {
    if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
      return crypto.randomUUID();
    }
    const bytes = new Uint8Array(16);
    if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
      crypto.getRandomValues(bytes);
    } else {
      for (let i = 0; i < 16; i++) bytes[i] = Math.floor(Math.random() * 256);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const hex = [...bytes].map(b => b.toString(16).padStart(2, '0')).join('');
    return hex.slice(0, 8) + '-' + hex.slice(8, 12) + '-' + hex.slice(12, 16) + '-' + hex.slice(16, 20) + '-' + hex.slice(20);
  }

  function safeUrl(raw) {
    if (typeof safeExternalUrl === 'function') {
      const checked = safeExternalUrl(raw);
      if (checked) return checked;
    }
    try {
      const s = String(raw || '').trim();
      if (!s) return null;
      const u = new URL(s);
      if (u.username || u.password) return null;
      if (u.protocol === 'https:') return u.toString();
      if (u.protocol === 'http:' && ['127.0.0.1', 'localhost', '[::1]', '::1'].includes(u.hostname)) {
        return u.toString();
      }
    } catch {}
    return null;
  }

  function fmtTime(iso) {
    if (!iso) return '—';
    try { if (typeof fmtDateTime === 'function') return fmtDateTime(iso); } catch {}
    const d = new Date(iso);
    if (!Number.isFinite(d.valueOf())) return String(iso);
    return d.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
  }

  function niceWord(v) {
    const s = String(v ?? '').replace(/[._-]+/g, ' ').trim();
    return s ? s[0].toUpperCase() + s.slice(1) : '—';
  }

  function shortId(id) {
    const s = String(id || '').trim();
    return s.length > 14 ? s.slice(0, 8) + '…' + s.slice(-4) : (s || '—');
  }

  function svgIcon(name) {
    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('class', 'intel-icon');
    const path = document.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', ICON_PATHS[name] || ICON_PATHS.shield);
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
      if (opts.name !== undefined) node.name = opts.name;
      if (opts.value !== undefined) node.value = String(opts.value);
      if (opts.placeholder !== undefined) node.placeholder = String(opts.placeholder);
      if (opts.disabled !== undefined) node.disabled = Boolean(opts.disabled);
      if (opts.checked !== undefined) node.checked = Boolean(opts.checked);
      if (opts.hidden !== undefined) node.hidden = Boolean(opts.hidden);
      if (opts.title !== undefined) node.title = String(opts.title);
      if (opts.forId !== undefined) node.htmlFor = String(opts.forId);
      if (opts.href !== undefined) node.href = String(opts.href);
      if (opts.target !== undefined) node.target = String(opts.target);
      if (opts.rel !== undefined) node.rel = String(opts.rel);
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

  function pill(text, tone = '') {
    return el('span', { cls: 'intel-pill' + (tone ? ' ' + tone : ''), text });
  }

  function statusTone(status) {
    const s = String(status || '').toLowerCase();
    if (s === 'done') return 'ok';
    if (s === 'queued' || s === 'running') return 'warn';
    if (s === 'failed') return 'stop';
    return '';
  }

  function isJobActive(job) {
    if (!job) return false;
    const s = String(job.status || '').toLowerCase();
    if (s === 'queued' || s === 'running') return true;
    return Number(job.remaining) > 0 && s !== 'cancelled';
  }

  function contactLabel(contactId, fallbackName = '') {
    if (!contactId) return 'Workspace-wide';
    const c = hostContactById(contactId);
    if (c?.name) return c.company ? c.name + ' · ' + c.company : c.name;
    if (fallbackName) return fallbackName;
    const match = activeSession?.prospects?.find(p => p.contact_id === contactId);
    if (match?.name) return match.name;
    return 'Contact ' + shortId(contactId);
  }

  function parseKeywords(raw) {
    const seen = new Set();
    const out = [];
    for (const part of String(raw || '').split(/[\n,]+/)) {
      const clean = part.replace(/\s+/g, ' ').trim();
      if (!clean) continue;
      const key = clean.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      out.push(clean);
    }
    return out;
  }

  function parseIntInRange(raw, min, max) {
    const s = String(raw ?? '').trim();
    if (!/^-?\d+$/.test(s)) return null;
    const n = Number(s);
    if (!Number.isSafeInteger(n) || n < min || n > max) return null;
    return n;
  }

  // ---------- Session lifecycle & state guards ----------

  function stopPolling() {
    if (pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function teardownSession() {
    dialogGeneration++;
    stopPolling();
    activeSession = null;
    const box = document.getElementById('pop');
    if (box) box.classList.remove('intel-dialog');
  }

  function bindPopCloseOnce() {
    if (popCloseBound) return;
    const box = document.getElementById('pop');
    if (!box) return;
    popCloseBound = true;
    box.addEventListener('close', () => {
      if (!box.open) teardownSession();
    });
  }

  function isSessionCurrent(sess) {
    if (!sess || sess !== activeSession || sess.gen !== dialogGeneration) return false;
    const box = document.getElementById('pop');
    const root = document.getElementById('intelRoot');
    if (!box || !box.open || !root || !root.isConnected) return false;
    const curS = getS();
    const curWs = curS?.workspace_id || getSelectedWorkspace();
    if (curWs !== sess.workspaceId) return false;
    if (getToken() !== sess.token) return false;
    return true;
  }

  function guardOrAbort(sess) {
    if (isSessionCurrent(sess)) return true;
    teardownSession();
    hostNotify('Workspace or session changed. Reopen Intelligence to continue.', true);
    hostCloseDialog();
    return false;
  }

  // ---------- API command wrappers with retry-reused request_id ----------

  function retryRequestId(sess, slot, cmdName, payloadWithoutKey) {
    const fp = JSON.stringify([cmdName, payloadWithoutKey]);
    const prev = sess.retryKeys.get(slot);
    if (prev && prev.fp === fp) return prev.key;
    const key = makeUuid();
    sess.retryKeys.set(slot, { fp, key });
    return key;
  }

  function clearRetryKey(sess, slot) {
    sess.retryKeys.delete(slot);
  }

  async function cmdRead(sess, name, args = {}) {
    if (!isSessionCurrent(sess)) throw new Error('Session changed.');
    const res = await callApiFetch('/api/command', { name, arguments: args }, false);
    if (!isSessionCurrent(sess)) throw new Error('Session changed.');
    return res;
  }

  async function cmdWrite(sess, slot, name, args = {}) {
    if (!guardOrAbort(sess)) throw new Error('Workspace or session changed.');
    const clean = { ...args };
    delete clean.request_id;
    const reqId = retryRequestId(sess, slot, name, clean);
    const payload = { ...clean, request_id: reqId };
    const res = await callApiFetch('/api/command', { name, arguments: payload }, true);
    if (!isSessionCurrent(sess)) throw new Error('Session changed.');
    clearRetryKey(sess, slot);
    return res;
  }

  // Data reloaded during a mutation is drawn with its controls disabled, so redraw every
  // section that reads sess.mutating once the mutation ends.
  function syncMutationState(sess) {
    if (!isSessionCurrent(sess)) return;
    renderIntelQuoteBox(sess);
    renderAiQuoteBox(sess);
    renderContactJobsSection(sess);
    renderAiHistory(sess);
    renderSettingsData(sess, false);
    if (sess.refs.fitSaveBtn) sess.refs.fitSaveBtn.disabled = !sess.fit?.can_manage || sess.mutating;
  }

  // ---------- Feedback helpers ----------

  function setFeedback(sess, statusText = '', errorText = '') {
    if (!isSessionCurrent(sess)) return;
    sess.statusText = statusText;
    sess.errorText = errorText;
    const sEl = sess.refs.status;
    const eEl = sess.refs.error;
    if (sEl) sEl.textContent = statusText;
    if (eEl) eEl.textContent = errorText;
  }

  // ---------- Data loaders (guarded against stale responses & workspace changes) ----------

  async function loadSummary(sess, syncForm = false) {
    const seq = ++sess.seq.summary;
    try {
      const data = await cmdRead(sess, 'credit_summary', {});
      if (!isSessionCurrent(sess) || seq !== sess.seq.summary) return null;
      sess.summary = data;
      sess.summaryError = '';
      if (syncForm || !sess.settingsFormDirty) {
        sess.settingsDraft = {
          ai_enabled: Boolean(data.ai_enabled),
          enrichment_enabled: Boolean(data.enrichment_enabled),
          ai_agents: Boolean(data.ai_agents),
          enrichment_agents: Boolean(data.enrichment_agents),
          monthly_limit: String(data.monthly_limit ?? 0)
        };
        sess.settingsFormDirty = false;
      }
      renderBanner(sess);
      renderSettingsData(sess, syncForm);
      renderContactAvailabilityNote(sess);
      renderAiAvailabilityNote(sess);
      schedulePolling(sess);
      return data;
    } catch (err) {
      if (!isSessionCurrent(sess) || seq !== sess.seq.summary) return null;
      sess.summaryError = err.message || 'Could not load usage summary.';
      renderBanner(sess);
      renderSettingsData(sess, false);
      return null;
    }
  }

  async function loadContactIntel(sess, contactId) {
    const target = String(contactId || '').trim();
    const seq = ++sess.seq.contact;
    sess.contactLoading = Boolean(target);
    sess.contactError = '';
    if (!target) {
      sess.contactData = null;
      sess.linkedinItems = null;
      sess.linkedinError = '';
      renderContactData(sess);
      return;
    }
    renderContactData(sess);
    try {
      const data = await cmdRead(sess, 'intelligence_get', { contact_id: target });
      if (!isSessionCurrent(sess) || seq !== sess.seq.contact || sess.contactId !== target) return;
      sess.contactData = data;
      sess.contactLoading = false;
      const prof = data?.profile && typeof data.profile === 'object' ? data.profile : {};
      const embedded = Array.isArray(prof[sess.linkedinKind]) ? prof[sess.linkedinKind] : null;
      if (sess.linkedinContactId !== target) {
        sess.linkedinContactId = target;
        sess.linkedinItems = embedded;
        sess.linkedinError = '';
      } else if (sess.linkedinItems === null && embedded) {
        sess.linkedinItems = embedded;
      }
      renderContactData(sess);
      schedulePolling(sess);
    } catch (err) {
      if (!isSessionCurrent(sess) || seq !== sess.seq.contact || sess.contactId !== target) return;
      sess.contactLoading = false;
      sess.contactError = err.message || 'Could not load contact intelligence.';
      renderContactData(sess);
    }
  }

  async function loadLinkedinActivity(sess, contactId, kind) {
    const target = String(contactId || '').trim();
    if (!target) return;
    const seq = ++sess.seq.linkedin;
    sess.linkedinLoading = true;
    sess.linkedinError = '';
    sess.linkedinContactId = target;
    renderLinkedinSection(sess);
    try {
      const data = await cmdRead(sess, 'linkedin_activity', { contact_id: target, kind, limit: 20 });
      if (!isSessionCurrent(sess) || seq !== sess.seq.linkedin || sess.contactId !== target || sess.linkedinKind !== kind) return;
      sess.linkedinLoading = false;
      sess.linkedinItems = Array.isArray(data?.items) ? data.items : [];
      renderLinkedinSection(sess);
    } catch (err) {
      if (!isSessionCurrent(sess) || seq !== sess.seq.linkedin || sess.contactId !== target || sess.linkedinKind !== kind) return;
      sess.linkedinLoading = false;
      sess.linkedinError = err.message || 'Could not load LinkedIn activity.';
      renderLinkedinSection(sess);
    }
  }

  async function loadProspectsTab(sess, syncFitInput = false) {
    const seq = ++sess.seq.prospects;
    sess.prospectsLoading = true;
    sess.prospectsError = '';
    renderProspectsData(sess, false);

    const fetchFeed = async () => {
      try {
        return await cmdRead(sess, 'signal_feed', { limit: 30 });
      } catch (err) {
        if (/unsupported command/i.test(String(err?.message || ''))) {
          return await cmdRead(sess, 'signal_list', { limit: 30 });
        }
        throw err;
      }
    };

    const [pRes, fRes, sRes] = await Promise.allSettled([
      cmdRead(sess, 'prospect_list', { limit: 50 }),
      cmdRead(sess, 'fit_get', {}),
      fetchFeed()
    ]);

    if (!isSessionCurrent(sess) || seq !== sess.seq.prospects) return;
    sess.prospectsLoading = false;
    const errs = [];

    if (pRes.status === 'fulfilled') {
      sess.prospects = Array.isArray(pRes.value?.items) ? pRes.value.items : [];
    } else {
      errs.push('Prospects: ' + (pRes.reason?.message || 'failed to load'));
    }

    if (fRes.status === 'fulfilled') {
      sess.fit = {
        keywords: Array.isArray(fRes.value?.keywords) ? fRes.value.keywords.map(String) : [],
        can_manage: Boolean(fRes.value?.can_manage)
      };
      if (syncFitInput || !sess.fitDirty) {
        sess.fitInputValue = sess.fit.keywords.join(', ');
        sess.fitDirty = false;
      }
    } else {
      errs.push('Fit keywords: ' + (fRes.reason?.message || 'failed to load'));
    }

    if (sRes.status === 'fulfilled') {
      sess.signalFeed = Array.isArray(sRes.value?.items) ? sRes.value.items : [];
    } else {
      errs.push('Signals: ' + (sRes.reason?.message || 'failed to load'));
    }

    sess.prospectsError = errs.join(' · ');
    renderProspectsData(sess, syncFitInput || !sess.fitDirty);
  }

  async function loadAiHistory(sess) {
    const seq = ++sess.seq.ai;
    sess.aiLoading = true;
    sess.aiError = '';
    renderAiHistory(sess);
    try {
      const args = { limit: 30 };
      if (sess.aiScope === 'contact' && sess.contactId) args.contact_id = sess.contactId;
      const data = await cmdRead(sess, 'ai_list', args);
      if (!isSessionCurrent(sess) || seq !== sess.seq.ai) return;
      sess.aiLoading = false;
      sess.aiJobs = Array.isArray(data?.items) ? data.items : [];
      renderAiHistory(sess);
      schedulePolling(sess);
    } catch (err) {
      if (!isSessionCurrent(sess) || seq !== sess.seq.ai) return;
      sess.aiLoading = false;
      sess.aiError = err.message || 'Could not load AI job history.';
      renderAiHistory(sess);
    }
  }

  function hasLiveJobs(sess) {
    const list = [
      ...(Array.isArray(sess.contactData?.jobs) ? sess.contactData.jobs : []),
      ...(Array.isArray(sess.aiJobs) ? sess.aiJobs : []),
      ...(Array.isArray(sess.summary?.history) ? sess.summary.history : [])
    ];
    return list.some(j => j && (j.status === 'queued' || j.status === 'running'));
  }

  function schedulePolling(sess) {
    stopPolling();
    if (!isSessionCurrent(sess) || !hasLiveJobs(sess)) return;
    pollTimer = setInterval(() => {
      if (!isSessionCurrent(sess)) {
        stopPolling();
        return;
      }
      if (document.hidden || sess.mutating) return;
      if (!hasLiveJobs(sess)) {
        stopPolling();
        return;
      }
      loadSummary(sess, false);
      if (sess.activeTab === 'contact' && sess.contactId) loadContactIntel(sess, sess.contactId);
      else if (sess.activeTab === 'ai') loadAiHistory(sess);
    }, 5000);
  }

  // ---------- Render helpers ----------

  function renderBanner(sess) {
    const host = sess.refs.banner;
    if (!host) return;
    host.replaceChildren();

    const meta = el('div', { cls: 'intel-banner-meta' });

    if (sess.summary) {
      const s = sess.summary;
      const limit = Number(s.monthly_limit ?? 0);
      const used = Number(s.used ?? 0);
      const held = Number(s.held ?? 0);
      const tone = limit === 0 ? 'warn' : (s.remaining === 0 ? 'stop' : 'ok');
      const text = limit === 0
        ? 'Provider requests paused'
        : `${used}${held ? ` + ${held} held` : ''} / ${limit} requests this month`;
      meta.appendChild(pill(text, tone));
    } else if (sess.summaryError) {
      meta.appendChild(pill('Usage unavailable', 'warn'));
    } else {
      meta.appendChild(pill('Loading usage…'));
    }

    const actions = el('div', { cls: 'intel-banner-actions' },
      el('button', {
        type: 'button',
        cls: 'btn sm',
        attrs: { 'data-intel-action': 'refresh', 'aria-label': 'Refresh intelligence data' },
        on: { click: () => refreshActiveTab(sess, true) }
      }, svgIcon('refresh'), 'Refresh')
    );

    host.append(meta, actions);
  }

  function renderTabs(sess) {
    const bar = sess.refs.tablist;
    if (!bar) return;
    bar.replaceChildren();
    for (const t of TABS) {
      const selected = sess.activeTab === t.id;
      const btn = el('button', {
        type: 'button',
        id: 'intel-tab-' + t.id,
        cls: 'intel-tab',
        text: t.label,
        attrs: {
          role: 'tab',
          'aria-selected': String(selected),
          'aria-controls': 'intel-panel-' + t.id,
          tabindex: selected ? '0' : '-1',
          'data-intel-tab': t.id
        },
        on: {
          click: () => switchTab(sess, t.id),
          keydown: e => onTabKeydown(sess, e, t.id)
        }
      });
      bar.appendChild(btn);
    }
    for (const t of TABS) {
      const panel = sess.refs.panels[t.id];
      if (panel) panel.hidden = sess.activeTab !== t.id;
    }
  }

  function onTabKeydown(sess, e, tabId) {
    const idx = TABS.findIndex(t => t.id === tabId);
    if (idx < 0) return;
    let next = -1;
    if (e.key === 'ArrowRight') next = (idx + 1) % TABS.length;
    else if (e.key === 'ArrowLeft') next = (idx - 1 + TABS.length) % TABS.length;
    else if (e.key === 'Home') next = 0;
    else if (e.key === 'End') next = TABS.length - 1;
    if (next < 0) return;
    e.preventDefault();
    switchTab(sess, TABS[next].id);
    document.getElementById('intel-tab-' + TABS[next].id)?.focus();
  }

  function switchTab(sess, nextTab, opts = {}) {
    if (!isSessionCurrent(sess) || !TAB_IDS.has(nextTab)) return;
    sess.activeTab = nextTab;
    setFeedback(sess, '', '');
    renderTabs(sess);
    if (nextTab === 'contact') {
      if (opts.contactId !== undefined) {
        setSelectedContact(sess, opts.contactId);
      } else {
        populateContactSelect(sess.refs.contactSelect, sess.contactId, false);
        if (sess.contactId && (!sess.contactData || sess.contactLoadedId !== sess.contactId)) {
          sess.contactLoadedId = sess.contactId;
          loadContactIntel(sess, sess.contactId);
        }
      }
    } else if (nextTab === 'prospects') {
      loadProspectsTab(sess, false);
    } else if (nextTab === 'ai') {
      populateContactSelect(sess.refs.aiContactSelect, sess.aiForm.contact_id, true);
      loadAiHistory(sess);
    } else if (nextTab === 'settings') {
      loadSummary(sess, false);
    }
  }

  function refreshActiveTab(sess, forceSyncForms = false) {
    if (!guardOrAbort(sess)) return;
    setFeedback(sess, '', '');
    loadSummary(sess, forceSyncForms);
    if (sess.activeTab === 'contact') {
      if (sess.contactId) {
        loadContactIntel(sess, sess.contactId);
        if (sess.linkedinFetchedExplicitly) loadLinkedinActivity(sess, sess.contactId, sess.linkedinKind);
      }
    } else if (sess.activeTab === 'prospects') {
      loadProspectsTab(sess, forceSyncForms);
    } else if (sess.activeTab === 'ai') {
      loadAiHistory(sess);
    }
  }

  // ---------- Contact selector helper ----------

  function populateContactSelect(selectEl, currentId, allowWorkspaceWide) {
    if (!selectEl) return;
    selectEl.replaceChildren();
    if (allowWorkspaceWide) {
      selectEl.appendChild(el('option', { value: '', text: 'Workspace-wide (no specific contact)' }));
    }
    const contacts = hostContacts();
    const seen = new Set();
    if (!allowWorkspaceWide && !contacts.length && !currentId) {
      selectEl.appendChild(el('option', { value: '', text: 'No contacts in workspace' }));
      selectEl.value = '';
      return;
    }
    if (currentId && !contacts.some(c => c.id === currentId)) {
      seen.add(currentId);
      selectEl.appendChild(el('option', { value: currentId, text: contactLabel(currentId) }));
    }
    for (const c of contacts) {
      if (seen.has(c.id)) continue;
      seen.add(c.id);
      const label = c.company ? c.name + ' · ' + c.company : (c.name || shortId(c.id));
      selectEl.appendChild(el('option', { value: c.id, text: label }));
    }
    selectEl.value = currentId || (allowWorkspaceWide ? '' : (contacts[0]?.id || ''));
  }

  function setSelectedContact(sess, contactId) {
    const next = String(contactId || '').trim();
    sess.contactId = next;
    sess.contactLoadedId = next;
    if (!sess.aiContactTouched) {
      sess.aiForm.contact_id = next;
      if (sess.refs.aiContactSelect) populateContactSelect(sess.refs.aiContactSelect, next, true);
    }
    sess.intelQuote = null;
    sess.intelConsent = false;
    sess.linkedinItems = null;
    sess.linkedinError = '';
    sess.linkedinFetchedExplicitly = false;
    clearRetryKey(sess, 'intelligence_run');
    populateContactSelect(sess.refs.contactSelect, next, false);
    renderIntelQuoteBox(sess);
    loadContactIntel(sess, next);
  }

  // ---------- Tab 1: Contact ----------

  function buildContactPanel(sess) {
    const panel = el('section', {
      id: 'intel-panel-contact',
      cls: 'intel-panel',
      attrs: { role: 'tabpanel', 'aria-labelledby': 'intel-tab-contact', 'data-intel-panel': 'contact' }
    });

    const contactSelect = el('select', {
      id: 'intelContactSelect',
      name: 'contact_id',
      attrs: { 'data-intel-contact-select': '' },
      on: {
        change: e => {
          if (!guardOrAbort(sess)) return;
          setSelectedContact(sess, e.target.value);
        }
      }
    });
    sess.refs.contactSelect = contactSelect;

    const contactHeaderMeta = el('div', { attrs: { 'data-intel-contact-header': '' } });
    sess.refs.contactHeaderMeta = contactHeaderMeta;

    const selectorCard = el('div', { cls: 'intel-card subtle' },
      el('div', { cls: 'intel-contact-bar' },
        el('label', { cls: 'intel-field', forId: 'intelContactSelect' }, 'Contact', contactSelect),
        contactHeaderMeta
      ),
      el('div', { attrs: { 'data-intel-contact-why': '' } })
    );
    sess.refs.contactWhy = selectorCard.querySelector('[data-intel-contact-why]');

    // Enrich / Research / Watch card
    const availNote = el('div', { attrs: { 'data-intel-contact-avail': '' } });
    sess.refs.contactAvail = availNote;

    const actionSelect = el('select', {
      id: 'intelResearchAction',
      name: 'action',
      attrs: { 'data-intel-research-action': '' },
      on: {
        change: e => {
          sess.intelForm.action = e.target.value;
          invalidateIntelQuote(sess);
          syncResearchFormVisibility(sess);
        }
      }
    }, RESEARCH_ACTIONS.map(a => el('option', { value: a.id, text: a.label })));
    actionSelect.value = sess.intelForm.action;
    sess.refs.researchAction = actionSelect;

    const runsInput = el('input', {
      id: 'intelWatchRuns',
      name: 'runs',
      type: 'number',
      value: String(sess.intelForm.runs),
      attrs: { min: '1', max: '30', step: '1', 'data-intel-watch-runs': '' },
      on: {
        input: e => {
          sess.intelForm.runs = e.target.value;
          invalidateIntelQuote(sess);
        }
      }
    });
    const runsField = el('label', { cls: 'intel-field', forId: 'intelWatchRuns' },
      'Weekly checks (1–30 runs)',
      runsInput,
      el('small', { text: 'Watch repeats weekly (every 7 days).' })
    );
    sess.refs.watchRunsField = runsField;
    sess.refs.watchRunsInput = runsInput;

    const includeLi = el('input', {
      id: 'intelIncludeLinkedin',
      name: 'include_linkedin',
      type: 'checkbox',
      checked: sess.intelForm.include_linkedin,
      attrs: { 'data-intel-include-linkedin': '' },
      on: {
        change: e => {
          sess.intelForm.include_linkedin = e.target.checked;
          invalidateIntelQuote(sess);
        }
      }
    });

    const actionDesc = el('p', { cls: 'intel-subcopy', attrs: { 'data-intel-research-desc': '' } });
    sess.refs.researchDesc = actionDesc;

    const quoteBtn = el('button', {
      type: 'submit',
      cls: 'btn sm',
      text: 'Preview request',
      attrs: { 'data-intel-action': 'intel-quote' }
    });
    sess.refs.intelQuoteBtn = quoteBtn;

    const quoteBoxHost = el('div');
    sess.refs.intelQuoteHost = quoteBoxHost;

    const researchForm = el('form', {
      attrs: { 'data-intel-research-form': '' },
      on: {
        submit: e => {
          e.preventDefault();
          e.stopPropagation();
          requestIntelQuote(sess);
        }
      }
    },
      el('div', { cls: 'intel-grid-2' },
        el('label', { cls: 'intel-field', forId: 'intelResearchAction' }, 'Action', actionSelect),
        runsField
      ),
      actionDesc,
      el('label', { cls: 'intel-check', forId: 'intelIncludeLinkedin' },
        includeLi,
        el('span', { text: 'Include LinkedIn profile and public activity in this lookup' })
      ),
      el('div', { cls: 'intel-form-row' },
        el('small', { cls: 'muted', text: 'Preview checks provider availability and remaining UTC month requests before running.' }),
        quoteBtn
      )
    );

    const actionsCard = el('div', { cls: 'intel-card' },
      el('div', { cls: 'intel-card-head' },
        el('h3', { text: 'Enrich, research & watch' })
      ),
      availNote,
      researchForm,
      quoteBoxHost
    );

    const factsCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'facts' } });
    const linkedinCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'linkedin-activity' } });
    const signalsCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'contact-signals' } });
    const jobsCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'contact-jobs' } });

    sess.refs.factsCard = factsCard;
    sess.refs.linkedinCard = linkedinCard;
    sess.refs.contactSignalsCard = signalsCard;
    sess.refs.contactJobsCard = jobsCard;

    panel.append(selectorCard, actionsCard, factsCard, linkedinCard, signalsCard, jobsCard);
    populateContactSelect(contactSelect, sess.contactId, false);
    syncResearchFormVisibility(sess);
    return panel;
  }

  function syncResearchFormVisibility(sess) {
    const isWatch = sess.intelForm.action === 'watch';
    if (sess.refs.watchRunsField) sess.refs.watchRunsField.hidden = !isWatch;
    const meta = RESEARCH_ACTIONS.find(a => a.id === sess.intelForm.action) || RESEARCH_ACTIONS[0];
    if (sess.refs.researchDesc) sess.refs.researchDesc.textContent = meta.desc;
  }

  function invalidateIntelQuote(sess) {
    sess.intelQuote = null;
    sess.intelConsent = false;
    clearRetryKey(sess, 'intelligence_run');
    renderIntelQuoteBox(sess);
  }

  function renderContactAvailabilityNote(sess) {
    const host = sess.refs.contactAvail;
    if (!host) return;
    host.replaceChildren();
    const s = sess.summary;
    if (!s) return;
    if (!s.enrichment_available) {
      host.appendChild(el('div', { cls: 'intel-note spaced' },
        el('span', { text: 'Enrichment provider credentials are not configured on this server. The server operator must configure keys server-side.' })
      ));
    } else if (!s.enrichment_enabled) {
      host.appendChild(el('div', { cls: 'intel-note spaced' },
        el('span', { text: 'Contact enrichment & research is currently turned off for this workspace.' }),
        s.can_manage
          ? el('button', {
              type: 'button',
              cls: 'btn sm',
              text: 'Open Usage & settings',
              on: { click: () => switchTab(sess, 'settings') }
            })
          : null
      ));
    }
  }

  function buildIntelPayload(sess) {
    const contactId = String(sess.contactId || '').trim();
    if (!contactId) return { error: 'Select a contact first.' };
    const action = sess.intelForm.action;
    if (!['enrich', 'research', 'watch'].includes(action)) return { error: 'Choose Enrich, Research, or Watch.' };
    const payload = {
      action,
      contact_id: contactId,
      include_linkedin: Boolean(sess.intelForm.include_linkedin)
    };
    if (action === 'watch') {
      const runs = parseIntInRange(sess.intelForm.runs, 1, 30);
      if (runs === null) return { error: 'Weekly watch runs must be a whole number between 1 and 30.' };
      payload.runs = runs;
    }
    return { payload };
  }

  async function requestIntelQuote(sess) {
    if (!guardOrAbort(sess) || sess.mutating) return;
    setFeedback(sess, '', '');
    const { payload, error } = buildIntelPayload(sess);
    if (error) {
      setFeedback(sess, '', error);
      return;
    }
    const seq = ++sess.seq.intelQuote;
    sess.intelQuoting = true;
    sess.intelQuote = null;
    sess.intelConsent = false;
    if (sess.refs.intelQuoteBtn) sess.refs.intelQuoteBtn.disabled = true;
    renderIntelQuoteBox(sess);
    try {
      const quote = await cmdRead(sess, 'intelligence_quote', payload);
      if (!isSessionCurrent(sess) || seq !== sess.seq.intelQuote) return;
      sess.intelQuoting = false;
      sess.intelQuote = { payload, quote };
      renderIntelQuoteBox(sess);
    } catch (err) {
      if (!isSessionCurrent(sess) || seq !== sess.seq.intelQuote) return;
      sess.intelQuoting = false;
      setFeedback(sess, '', err.message || 'Could not preview enrichment request.');
      renderIntelQuoteBox(sess);
    } finally {
      if (isSessionCurrent(sess) && sess.refs.intelQuoteBtn) sess.refs.intelQuoteBtn.disabled = false;
    }
  }

  async function runIntelFromQuote(sess) {
    if (!guardOrAbort(sess) || sess.mutating) return;
    const entry = sess.intelQuote;
    if (!entry?.quote?.available || !entry.quote.quote_id) {
      setFeedback(sess, '', 'Request a valid preview before running.');
      return;
    }
    if (!sess.intelConsent) {
      setFeedback(sess, '', 'Confirm consent before running this request.');
      return;
    }
    sess.mutating = true;
    setFeedback(sess, '', '');
    renderIntelQuoteBox(sess);
    try {
      const args = {
        ...entry.payload,
        quote_id: entry.quote.quote_id,
        max_credits: 0
      };
      const res = await cmdWrite(sess, 'intelligence_run', 'intelligence_run', args);
      if (!isSessionCurrent(sess)) return;
      sess.intelQuote = null;
      sess.intelConsent = false;
      const msg = niceWord(entry.payload.action) + ' queued (' + niceWord(res?.status || 'queued') + ').';
      setFeedback(sess, msg, '');
      hostNotify(msg);
      await Promise.all([loadContactIntel(sess, sess.contactId), loadSummary(sess, false)]);
    } catch (err) {
      if (!isSessionCurrent(sess)) return;
      setFeedback(sess, '', err.message || 'Could not start request.');
    } finally {
      if (isSessionCurrent(sess)) {
        sess.mutating = false;
        syncMutationState(sess);
      }
    }
  }

  function renderIntelQuoteBox(sess) {
    const host = sess.refs.intelQuoteHost;
    if (!host) return;
    host.replaceChildren();
    if (sess.intelQuoting) {
      host.appendChild(el('div', { cls: 'intel-loading', text: 'Checking provider availability and request quota…' }));
      return;
    }
    const entry = sess.intelQuote;
    if (!entry) return;
    const q = entry.quote || {};
    const available = Boolean(q.available && q.quote_id);
    const repeat = Number(q.repeat_days || 0);
    const runs = Number(q.runs || 1);
    const scheduleLabel = repeat > 0
      ? `${runs} runs · every ${repeat} day${repeat === 1 ? '' : 's'}`
      : 'Single run';

    const consentBox = available
      ? el('label', { cls: 'intel-check', forId: 'intelConsentEnrich' },
          el('input', {
            id: 'intelConsentEnrich',
            type: 'checkbox',
            checked: sess.intelConsent,
            disabled: sess.mutating,
            attrs: { 'data-intel-consent': 'intelligence' },
            on: {
              change: e => {
                sess.intelConsent = e.target.checked;
                renderIntelQuoteBox(sess);
              }
            }
          }),
          el('span', { text: 'I approve these requests. My provider may charge for each lookup.' })
        )
      : null;

    const box = el('div', {
      cls: 'intel-quote-box' + (available ? '' : ' unavailable'),
      attrs: { 'data-intel-quote-box': 'intelligence' }
    },
      el('div', { cls: 'intel-quote-head' },
        el('strong', { text: 'Preview: ' + niceWord(entry.payload.action) }),
        pill(available ? 'Ready' : 'Unavailable', available ? 'ok' : 'warn')
      ),
      q.reason ? el('p', { cls: 'intel-subcopy', text: q.reason }) : null,
      el('div', { cls: 'intel-quote-grid' },
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Total requests' }), el('strong', { text: String(q.total_requests ?? q.requests ?? '—') })),
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Schedule' }), el('strong', { text: scheduleLabel })),
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Remaining (UTC month)' }), el('strong', { text: q.remaining !== undefined && q.remaining !== null ? String(q.remaining) : '—' })),
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Harksome charge' }), el('strong', { text: 'None (self-hosted)' }))
      ),
      Array.isArray(q.data_fields) ? el('p', { cls: 'intel-subcopy', text: 'Shared with your provider · ' + q.data_fields.map(f => f === 'linkedin_url' ? 'LinkedIn profile URL' : f).join(', ') }) : null,
      q.exceeds_remaining ? el('p', { cls: 'notice', text: 'This schedule exceeds the requests left this month. Later runs will wait for available budget.' }) : null,
      consentBox,
      el('div', { cls: 'intel-quote-actions' },
        el('button', {
          type: 'button',
          cls: 'btn sm',
          text: 'Dismiss',
          disabled: sess.mutating,
          on: { click: () => invalidateIntelQuote(sess) }
        }),
        available
          ? el('button', {
              type: 'button',
              cls: 'btn sm pri',
              text: sess.mutating ? 'Running…' : 'Confirm & run',
              disabled: !sess.intelConsent || sess.mutating,
              attrs: { 'data-intel-action': 'intel-run' },
              on: { click: () => runIntelFromQuote(sess) }
            })
          : null
      )
    );
    host.appendChild(box);
  }

  function renderContactData(sess) {
    renderContactHeader(sess);
    renderFactsSection(sess);
    renderLinkedinSection(sess);
    renderContactSignalsSection(sess);
    renderContactJobsSection(sess);
  }

  function renderContactHeader(sess) {
    const metaHost = sess.refs.contactHeaderMeta;
    const whyHost = sess.refs.contactWhy;
    if (!metaHost || !whyHost) return;
    metaHost.replaceChildren();
    whyHost.replaceChildren();

    if (!sess.contactId) return;
    const d = sess.contactData;
    const badges = el('div', { cls: 'intel-contact-badges' });
    if (d) {
      if (d.score !== null && d.score !== undefined) {
        badges.appendChild(pill('Fit score ' + d.score, 'accent'));
      } else {
        badges.appendChild(pill('Not scored yet'));
      }
      if (d.watching) badges.appendChild(pill('Watching weekly', 'ok'));
    } else if (sess.contactLoading) {
      badges.appendChild(pill('Loading…'));
    }
    metaHost.appendChild(badges);

    const why = Array.isArray(d?.why) ? d.why.filter(Boolean) : [];
    if (why.length) {
      whyHost.appendChild(el('ul', { cls: 'intel-why-list' }, why.map(r => el('li', { text: String(r) }))));
    }
  }

  function renderFactsSection(sess) {
    const card = sess.refs.factsCard;
    if (!card) return;
    card.replaceChildren();
    card.appendChild(el('div', { cls: 'intel-card-head' }, el('h3', { text: 'Contact facts & profile' })));

    if (!sess.contactId) {
      card.appendChild(el('div', { cls: 'intel-empty', text: 'Select a contact to view enriched facts and signals.' }));
      return;
    }
    if (sess.contactLoading && !sess.contactData) {
      card.appendChild(el('div', { cls: 'intel-loading', text: 'Loading contact intelligence…' }));
      return;
    }
    if (sess.contactError) {
      card.appendChild(el('div', { cls: 'intel-note danger' }, el('span', { text: sess.contactError })));
      return;
    }

    const p = sess.contactData?.profile && typeof sess.contactData.profile === 'object' ? sess.contactData.profile : {};
    const scalarFields = [
      ['Headline', p.headline],
      ['Role', p.role],
      ['Company', p.company],
      ['Location', p.location],
      ['Industry', p.industry],
      ['Headcount', p.headcount],
      ['Website', p.website]
    ].filter(([, val]) => typeof val === 'string' && val.trim());

    const skills = Array.isArray(p.skills) ? p.skills.filter(s => typeof s === 'string' && s.trim()) : [];
    const experience = Array.isArray(p.experience) ? p.experience.filter(s => typeof s === 'string' && s.trim()) : [];
    const education = Array.isArray(p.education) ? p.education.filter(s => typeof s === 'string' && s.trim()) : [];
    const about = typeof p.about === 'string' && p.about.trim() ? p.about.trim() : '';

    if (!scalarFields.length && !about && !skills.length && !experience.length && !education.length) {
      card.appendChild(el('div', { cls: 'intel-empty', text: 'No saved profile facts yet. Preview and run Enrich or Research above.' }));
      return;
    }

    if (scalarFields.length) {
      const grid = el('div', { cls: 'intel-facts-grid' });
      for (const [label, raw] of scalarFields) {
        const val = raw.trim();
        let valueNode;
        if (label === 'Website') {
          const href = safeUrl(val);
          valueNode = href
            ? el('a', { href, target: '_blank', rel: 'noopener noreferrer', text: val })
            : el('span', { text: val });
        } else {
          valueNode = el('span', { text: val });
        }
        grid.appendChild(el('div', { cls: 'intel-fact-item' }, el('small', { text: label }), valueNode));
      }
      card.appendChild(grid);
    }

    if (about) {
      card.appendChild(el('div', { cls: 'intel-about', text: about }));
    }

    if (skills.length) {
      card.appendChild(el('div', { cls: 'intel-list-block' },
        el('h4', { text: 'Skills' }),
        el('div', { cls: 'intel-chip-row' }, skills.map(sk => pill(sk)))
      ));
    }

    if (experience.length) {
      card.appendChild(el('div', { cls: 'intel-list-block' },
        el('h4', { text: 'Experience' }),
        el('ul', { cls: 'intel-plain-list' }, experience.map(item => el('li', { text: item })))
      ));
    }

    if (education.length) {
      card.appendChild(el('div', { cls: 'intel-list-block' },
        el('h4', { text: 'Education' }),
        el('ul', { cls: 'intel-plain-list' }, education.map(item => el('li', { text: item })))
      ));
    }
  }

  function renderLinkedinSection(sess) {
    const card = sess.refs.linkedinCard;
    if (!card) return;
    card.replaceChildren();

    const prof = sess.contactData?.profile && typeof sess.contactData.profile === 'object' ? sess.contactData.profile : {};
    const seg = el('div', { cls: 'intel-seg', attrs: { role: 'group', 'aria-label': 'LinkedIn activity type' } },
      LINKEDIN_KINDS.map(k => {
        const count = Array.isArray(prof[k.id]) ? prof[k.id].length : null;
        return el('button', {
          type: 'button',
          text: count ? `${k.label} (${count})` : k.label,
          disabled: !sess.contactId,
          attrs: {
            'aria-pressed': String(sess.linkedinKind === k.id),
            'data-intel-linkedin-kind': k.id
          },
          on: {
            click: () => {
              if (!guardOrAbort(sess) || !sess.contactId) return;
              sess.linkedinKind = k.id;
              sess.linkedinFetchedExplicitly = true;
              sess.linkedinItems = Array.isArray(prof[k.id]) ? prof[k.id] : null;
              loadLinkedinActivity(sess, sess.contactId, k.id);
            }
          }
        });
      })
    );

    const loadBtn = el('button', {
      type: 'button',
      cls: 'btn sm',
      text: 'Load activity',
      disabled: !sess.contactId || sess.linkedinLoading,
      attrs: { 'data-intel-action': 'linkedin-activity' },
      on: {
        click: () => {
          if (!guardOrAbort(sess) || !sess.contactId) return;
          sess.linkedinFetchedExplicitly = true;
          loadLinkedinActivity(sess, sess.contactId, sess.linkedinKind);
        }
      }
    });

    card.appendChild(el('div', { cls: 'intel-card-head' },
      el('h3', { text: 'LinkedIn activity' }),
      el('div', { cls: 'intel-banner-actions' }, seg, loadBtn)
    ));

    if (!sess.contactId) {
      card.appendChild(el('div', { cls: 'intel-empty', text: 'Select a contact to view saved LinkedIn activity.' }));
      return;
    }
    if (sess.linkedinLoading) {
      card.appendChild(el('div', { cls: 'intel-loading', text: 'Loading LinkedIn ' + sess.linkedinKind + '…' }));
      return;
    }
    if (sess.linkedinError) {
      card.appendChild(el('div', { cls: 'intel-note danger' }, el('span', { text: sess.linkedinError })));
      return;
    }

    const items = Array.isArray(sess.linkedinItems)
      ? sess.linkedinItems
      : (Array.isArray(prof[sess.linkedinKind]) ? prof[sess.linkedinKind] : []);

    if (!items.length) {
      card.appendChild(el('div', {
        cls: 'intel-empty',
        text: `No LinkedIn ${sess.linkedinKind} recorded for this contact yet.`
      }));
      return;
    }

    const list = el('div', { cls: 'intel-stack', attrs: { 'data-intel-linkedin-list': '' } });
    for (const item of items) {
      if (!item || typeof item !== 'object') continue;
      const href = safeUrl(item.url);
      list.appendChild(el('article', { cls: 'intel-item' },
        el('div', { cls: 'intel-item-top' },
          el('span', { cls: 'intel-item-meta', text: item.date ? fmtTime(item.date) : 'Undated' }),
          href
            ? el('a', { cls: 'intel-ext-link', href, target: '_blank', rel: 'noopener noreferrer' }, 'Open source', svgIcon('external'))
            : null
        ),
        el('div', { cls: 'intel-item-text', text: item.text || '—' })
      ));
    }
    card.appendChild(list);
  }

  function renderSignalItem(sess, sig, showContactLink) {
    const isDelta = sig.baseline === false;
    const href = safeUrl(sig.url);
    const meta = el('div', { cls: 'intel-item-meta' },
      pill(isDelta ? 'Change' : 'Baseline', isDelta ? 'accent' : ''),
      sig.kind ? pill(niceWord(sig.kind)) : null,
      el('span', { text: fmtTime(sig.created_at) })
    );

    const right = el('div', { cls: 'intel-item-actions' });
    if (showContactLink && sig.contact_id) {
      right.appendChild(el('button', {
        type: 'button',
        cls: 'link',
        text: contactLabel(sig.contact_id),
        attrs: { 'data-intel-open-contact': sig.contact_id },
        on: { click: () => switchTab(sess, 'contact', { contactId: sig.contact_id }) }
      }));
    }
    if (href) {
      right.appendChild(el('a', { cls: 'intel-ext-link', href, target: '_blank', rel: 'noopener noreferrer' }, 'Source', svgIcon('external')));
    }

    return el('article', {
      cls: 'intel-item' + (isDelta ? ' delta' : ''),
      attrs: { 'data-intel-signal-id': sig.id || '', 'data-intel-signal-baseline': String(Boolean(sig.baseline)) }
    },
      el('div', { cls: 'intel-item-top' }, meta, right),
      el('div', { cls: 'intel-item-text', text: sig.summary || '—' })
    );
  }

  function renderContactSignalsSection(sess) {
    const card = sess.refs.contactSignalsCard;
    if (!card) return;
    card.replaceChildren();

    const all = Array.isArray(sess.contactData?.signals) ? sess.contactData.signals : [];
    const deltaCount = all.filter(s => s && s.baseline === false).length;

    const filterBar = el('div', { cls: 'intel-seg', attrs: { role: 'group', 'aria-label': 'Filter contact signals' } },
      el('button', {
        type: 'button',
        text: `All (${all.length})`,
        attrs: { 'aria-pressed': String(sess.contactSignalFilter === 'all'), 'data-intel-signal-filter': 'all' },
        on: { click: () => { sess.contactSignalFilter = 'all'; renderContactSignalsSection(sess); } }
      }),
      el('button', {
        type: 'button',
        text: `Changes (${deltaCount})`,
        attrs: { 'aria-pressed': String(sess.contactSignalFilter === 'delta'), 'data-intel-signal-filter': 'delta' },
        on: { click: () => { sess.contactSignalFilter = 'delta'; renderContactSignalsSection(sess); } }
      })
    );

    card.appendChild(el('div', { cls: 'intel-card-head' },
      el('h3', { text: 'Delta signals' }),
      filterBar
    ));

    if (!sess.contactId) {
      card.appendChild(el('div', { cls: 'intel-empty', text: 'Select a contact to inspect delta signals.' }));
      return;
    }

    const filtered = sess.contactSignalFilter === 'delta' ? all.filter(s => s && s.baseline === false) : all;
    if (!filtered.length) {
      card.appendChild(el('div', {
        cls: 'intel-empty',
        text: sess.contactSignalFilter === 'delta'
          ? 'No change signals detected yet. Initial snapshots are marked Baseline.'
          : 'No signals recorded for this contact yet.'
      }));
      return;
    }

    const list = el('div', { cls: 'intel-stack', attrs: { 'data-intel-contact-signals-list': '' } });
    for (const sig of filtered) list.appendChild(renderSignalItem(sess, sig, false));
    card.appendChild(list);
  }

  function renderJobCard(sess, job, opts = {}) {
    const isAi = AI_ACTION_IDS.has(String(job.action || '').toLowerCase());
    const active = isJobActive(job);
    const meta = el('div', { cls: 'intel-item-meta' },
      pill(niceWord(job.action || 'job')),
      pill(niceWord(job.status || 'unknown'), statusTone(job.status)),
      el('span', { text: fmtTime(job.created_at) })
    );
    if (Number(job.remaining) > 0) {
      meta.appendChild(pill(`${job.remaining} future run${Number(job.remaining) === 1 ? '' : 's'}`));
    }
    if (job.next_at) {
      meta.appendChild(el('span', { text: 'Next: ' + fmtTime(job.next_at) }));
    }

    const actions = el('div', { cls: 'intel-item-actions' });
    if (opts.showContact && job.contact_id) {
      actions.appendChild(el('button', {
        type: 'button',
        cls: 'link',
        text: contactLabel(job.contact_id),
        attrs: { 'data-intel-open-contact': job.contact_id },
        on: { click: () => switchTab(sess, 'contact', { contactId: job.contact_id }) }
      }));
    }
    if (job.answer) {
      actions.appendChild(el('button', {
        type: 'button',
        cls: 'btn sm',
        attrs: { 'data-intel-action': 'copy-answer', 'data-job-id': job.id || '' },
        on: { click: () => copySafeText(job.answer, 'Output') }
      }, svgIcon('copy'), 'Copy'));
    }
    if (active && job.id) {
      const stopCmd = isAi ? 'ai_cancel' : 'intelligence_stop';
      const actionAttr = isAi ? 'ai-cancel' : 'intel-stop';
      const btnLabel = isAi ? 'Cancel' : 'Stop';
      actions.appendChild(el('button', {
        type: 'button',
        cls: 'btn sm red',
        text: sess.cancellingId === job.id ? 'Stopping…' : btnLabel,
        disabled: sess.mutating,
        attrs: { 'data-intel-action': actionAttr, 'data-job-id': job.id },
        on: { click: () => stopOrCancelJob(sess, job, stopCmd) }
      }));
    }

    return el('article', {
      cls: 'intel-item',
      attrs: { 'data-intel-job-id': job.id || '', 'data-intel-job-status': job.status || '' }
    },
      el('div', { cls: 'intel-item-top' }, meta, actions),
      job.objective ? el('div', { cls: 'intel-item-text', text: job.objective }) : null,
      job.answer ? el('div', { cls: 'intel-answer', text: job.answer }) : null,
      job.reason ? el('small', { cls: 'muted', text: job.reason }) : null
    );
  }

  async function stopOrCancelJob(sess, job, cmdName) {
    if (!guardOrAbort(sess) || sess.mutating || !job?.id) return;
    sess.mutating = true;
    sess.cancellingId = job.id;
    setFeedback(sess, '', '');
    renderContactJobsSection(sess);
    renderAiHistory(sess);
    renderSettingsHistory(sess);
    try {
      await cmdWrite(sess, cmdName + ':' + job.id, cmdName, { id: job.id });
      if (!isSessionCurrent(sess)) return;
      const msg = cmdName === 'ai_cancel' ? 'AI job cancelled.' : 'Intelligence job stopped.';
      setFeedback(sess, msg, '');
      hostNotify(msg);
      const tasks = [loadSummary(sess, false)];
      if (sess.contactId && sess.activeTab === 'contact') tasks.push(loadContactIntel(sess, sess.contactId));
      if (sess.activeTab === 'ai') tasks.push(loadAiHistory(sess));
      await Promise.all(tasks);
    } catch (err) {
      if (!isSessionCurrent(sess)) return;
      setFeedback(sess, '', err.message || 'Could not stop job.');
    } finally {
      if (isSessionCurrent(sess)) {
        sess.mutating = false;
        sess.cancellingId = '';
        syncMutationState(sess);
      }
    }
  }

  function renderContactJobsSection(sess) {
    const card = sess.refs.contactJobsCard;
    if (!card) return;
    card.replaceChildren();
    card.appendChild(el('div', { cls: 'intel-card-head' }, el('h3', { text: 'Recent contact jobs' })));

    const jobs = Array.isArray(sess.contactData?.jobs) ? sess.contactData.jobs : [];
    if (!jobs.length) {
      card.appendChild(el('div', { cls: 'intel-empty', text: 'No enrichment, research, or watch runs for this contact yet.' }));
      return;
    }
    const list = el('div', { cls: 'intel-stack' });
    for (const job of jobs) list.appendChild(renderJobCard(sess, job, { showContact: false }));
    card.appendChild(list);
  }

  // ---------- Tab 2: Prospects & Fit ----------

  function buildProspectsPanel(sess) {
    const panel = el('section', {
      id: 'intel-panel-prospects',
      cls: 'intel-panel',
      hidden: true,
      attrs: { role: 'tabpanel', 'aria-labelledby': 'intel-tab-prospects', 'data-intel-panel': 'prospects' }
    });

    const fitChips = el('div', { cls: 'intel-chip-row', attrs: { 'data-intel-fit-chips': '' } });
    const fitInput = el('textarea', {
      id: 'intelFitInput',
      name: 'keywords',
      placeholder: 'Enter comma- or newline-separated fit keywords, e.g. VP Engineering, DevTools, Series B',
      attrs: { 'data-intel-fit-input': '', rows: '2' },
      on: {
        input: e => {
          sess.fitInputValue = e.target.value;
          sess.fitDirty = true;
          clearRetryKey(sess, 'fit_save');
          updateFitCountHint(sess);
        }
      }
    });
    const fitCountHint = el('small', { cls: 'muted' });
    const fitSaveBtn = el('button', {
      type: 'submit',
      cls: 'btn sm pri',
      text: 'Save fit keywords',
      attrs: { 'data-intel-action': 'fit-save' }
    });
    const fitReadonlyNote = el('p', {
      cls: 'intel-subcopy',
      hidden: true,
      text: 'Only workspace owners can change fit keywords.'
    });

    const fitForm = el('form', {
      id: 'intelFitForm',
      attrs: { 'data-intel-fit-form': '' },
      on: {
        submit: e => {
          e.preventDefault();
          e.stopPropagation();
          saveFitKeywords(sess);
        }
      }
    },
      el('label', { cls: 'intel-field', forId: 'intelFitInput' }, 'Fit keywords (owner only)', fitInput),
      el('div', { cls: 'intel-form-row' }, fitCountHint, fitSaveBtn)
    );

    const fitCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'fit' } },
      el('div', { cls: 'intel-card-head' }, el('h3', { text: 'Workspace fit keywords' })),
      el('p', { cls: 'intel-subcopy', text: 'Keywords used to prioritize contacts across your workspace.' }),
      fitChips,
      fitReadonlyNote,
      fitForm
    );

    const prospectsErrorHost = el('div');
    const prospectsCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'prospects' } });
    const feedCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'signal-feed' } });

    sess.refs.fitChips = fitChips;
    sess.refs.fitInput = fitInput;
    sess.refs.fitCountHint = fitCountHint;
    sess.refs.fitSaveBtn = fitSaveBtn;
    sess.refs.fitForm = fitForm;
    sess.refs.fitReadonlyNote = fitReadonlyNote;
    sess.refs.prospectsErrorHost = prospectsErrorHost;
    sess.refs.prospectsCard = prospectsCard;
    sess.refs.feedCard = feedCard;

    panel.append(prospectsErrorHost, fitCard, prospectsCard, feedCard);
    return panel;
  }

  function updateFitCountHint(sess) {
    if (!sess.refs.fitCountHint) return;
    const count = parseKeywords(sess.fitInputValue).length;
    sess.refs.fitCountHint.textContent = count === 0
      ? 'No keywords entered (saving clears workspace fit keywords).'
      : `${count} unique keyword${count === 1 ? '' : 's'} ready to save.`;
  }

  async function saveFitKeywords(sess) {
    if (!guardOrAbort(sess) || sess.mutating) return;
    if (!sess.fit?.can_manage) {
      setFeedback(sess, '', 'Only workspace owners can update fit keywords.');
      return;
    }
    const keywords = parseKeywords(sess.fitInputValue);
    sess.mutating = true;
    setFeedback(sess, '', '');
    if (sess.refs.fitSaveBtn) sess.refs.fitSaveBtn.disabled = true;
    try {
      await cmdWrite(sess, 'fit_save', 'fit_save', { keywords });
      if (!isSessionCurrent(sess)) return;
      sess.fitDirty = false;
      setFeedback(sess, 'Fit keywords saved.', '');
      hostNotify('Fit keywords saved.');
      await loadProspectsTab(sess, true);
    } catch (err) {
      if (!isSessionCurrent(sess)) return;
      setFeedback(sess, '', err.message || 'Could not save fit keywords.');
    } finally {
      if (isSessionCurrent(sess)) {
        sess.mutating = false;
        syncMutationState(sess);
      }
    }
  }

  function renderProspectsData(sess, syncInput) {
    const errHost = sess.refs.prospectsErrorHost;
    if (errHost) {
      errHost.replaceChildren();
      if (sess.prospectsError) {
        errHost.appendChild(el('div', { cls: 'intel-note danger' }, el('span', { text: sess.prospectsError })));
      }
    }

    // Fit chips & controls
    const chipsHost = sess.refs.fitChips;
    if (chipsHost) {
      chipsHost.replaceChildren();
      const kws = sess.fit?.keywords || [];
      if (kws.length) {
        for (const kw of kws) chipsHost.appendChild(pill(kw, 'accent'));
      } else {
        chipsHost.appendChild(el('small', { cls: 'muted', text: 'No fit keywords set yet.' }));
      }
    }
    if (syncInput && sess.refs.fitInput) {
      sess.refs.fitInput.value = sess.fitInputValue;
    }
    const canManage = Boolean(sess.fit?.can_manage);
    if (sess.refs.fitForm) sess.refs.fitForm.hidden = !canManage;
    if (sess.refs.fitReadonlyNote) sess.refs.fitReadonlyNote.hidden = !sess.fit || canManage;
    if (sess.refs.fitSaveBtn) sess.refs.fitSaveBtn.disabled = !canManage || sess.mutating;
    updateFitCountHint(sess);

    // Prospects ranking
    const pCard = sess.refs.prospectsCard;
    if (pCard) {
      pCard.replaceChildren();
      pCard.appendChild(el('div', { cls: 'intel-card-head' },
        el('h3', { text: 'Prioritized prospects' }),
        sess.prospects ? pill(`${sess.prospects.length} ranked`) : null
      ));
      if (sess.prospectsLoading && !sess.prospects) {
        pCard.appendChild(el('div', { cls: 'intel-loading', text: 'Loading workspace prospects…' }));
      } else if (!sess.prospects || !sess.prospects.length) {
        pCard.appendChild(el('div', { cls: 'intel-empty', text: 'No prioritized prospects yet. Save fit keywords or enrich contacts to score prospects.' }));
      } else {
        const list = el('div', { cls: 'intel-stack', attrs: { 'data-intel-prospect-list': '' } });
        for (const item of sess.prospects) {
          if (!item || !item.contact_id) continue;
          const why = Array.isArray(item.why) ? item.why.filter(Boolean) : [];
          list.appendChild(el('article', { cls: 'intel-prospect-row', attrs: { 'data-intel-prospect-id': item.contact_id } },
            el('div', { cls: 'intel-prospect-main' },
              el('div', { cls: 'intel-prospect-title' },
                el('strong', { text: item.name || contactLabel(item.contact_id) }),
                item.score !== null && item.score !== undefined
                  ? pill('Score ' + item.score, 'accent')
                  : pill('Unscored')
              ),
              why.length ? el('ul', { cls: 'intel-why-list' }, why.map(w => el('li', { text: String(w) }))) : null
            ),
            el('button', {
              type: 'button',
              cls: 'btn sm',
              text: 'Inspect',
              attrs: { 'data-intel-open-contact': item.contact_id },
              on: { click: () => switchTab(sess, 'contact', { contactId: item.contact_id }) }
            })
          ));
        }
        pCard.appendChild(list);
      }
    }

    renderSignalFeedSection(sess);
  }

  function renderSignalFeedSection(sess) {
    const fCard = sess.refs.feedCard;
    if (!fCard) return;
    fCard.replaceChildren();

    const all = Array.isArray(sess.signalFeed) ? sess.signalFeed : [];
    const deltaCount = all.filter(s => s && s.baseline === false).length;

    const filter = el('div', { cls: 'intel-seg', attrs: { role: 'group', 'aria-label': 'Filter workspace signal feed' } },
      el('button', {
        type: 'button',
        text: `All (${all.length})`,
        attrs: { 'aria-pressed': String(sess.feedFilter === 'all'), 'data-intel-feed-filter': 'all' },
        on: { click: () => { sess.feedFilter = 'all'; renderSignalFeedSection(sess); } }
      }),
      el('button', {
        type: 'button',
        text: `Changes (${deltaCount})`,
        attrs: { 'aria-pressed': String(sess.feedFilter === 'delta'), 'data-intel-feed-filter': 'delta' },
        on: { click: () => { sess.feedFilter = 'delta'; renderSignalFeedSection(sess); } }
      })
    );

    fCard.appendChild(el('div', { cls: 'intel-card-head' },
      el('h3', { text: 'Workspace signals' }),
      filter
    ));

    if (sess.prospectsLoading && !sess.signalFeed) {
      fCard.appendChild(el('div', { cls: 'intel-loading', text: 'Loading workspace signals…' }));
      return;
    }
    const items = sess.feedFilter === 'delta' ? all.filter(s => s && s.baseline === false) : all;
    if (!items.length) {
      fCard.appendChild(el('div', {
        cls: 'intel-empty',
        text: sess.feedFilter === 'delta'
          ? 'No change signals across the workspace yet.'
          : 'No workspace signals recorded yet.'
      }));
      return;
    }
    const list = el('div', { cls: 'intel-stack', attrs: { 'data-intel-signal-feed-list': '' } });
    for (const sig of items) list.appendChild(renderSignalItem(sess, sig, true));
    fCard.appendChild(list);
  }

  // ---------- Tab 3: AI Objectives & History ----------

  function buildAiPanel(sess) {
    const panel = el('section', {
      id: 'intel-panel-ai',
      cls: 'intel-panel',
      hidden: true,
      attrs: { role: 'tabpanel', 'aria-labelledby': 'intel-tab-ai', 'data-intel-panel': 'ai' }
    });

    const availNote = el('div', { attrs: { 'data-intel-ai-avail': '' } });
    sess.refs.aiAvail = availNote;

    const actionSelect = el('select', {
      id: 'intelAiAction',
      name: 'action',
      attrs: { 'data-intel-ai-action': '' },
      on: {
        change: e => {
          sess.aiForm.action = e.target.value;
          invalidateAiQuote(sess);
          syncAiFormVisibility(sess);
        }
      }
    }, AI_ACTIONS.map(a => el('option', { value: a.id, text: a.label })));
    actionSelect.value = sess.aiForm.action;

    const contactSelect = el('select', {
      id: 'intelAiContact',
      name: 'contact_id',
      attrs: { 'data-intel-ai-contact': '' },
      on: {
        change: e => {
          sess.aiContactTouched = true;
          sess.aiForm.contact_id = e.target.value;
          invalidateAiQuote(sess);
        }
      }
    });
    sess.refs.aiContactSelect = contactSelect;

    const contactLabelText = el('span', { text: 'Contact' });
    sess.refs.aiContactLabel = contactLabelText;

    const objectiveInput = el('textarea', {
      id: 'intelAiObjective',
      name: 'objective',
      placeholder: 'Describe the analysis, draft, strategy, campaign, or newsletter objective…',
      attrs: { maxlength: '2000', required: true, 'data-intel-ai-objective': '' },
      on: {
        input: e => {
          sess.aiForm.objective = e.target.value;
          invalidateAiQuote(sess);
        }
      }
    });
    objectiveInput.value = sess.aiForm.objective;
    sess.refs.aiObjective = objectiveInput;

    const repeatSelect = el('select', {
      id: 'intelAiRepeat',
      name: 'repeat_days',
      attrs: { 'data-intel-ai-repeat': '' },
      on: {
        change: e => {
          sess.aiForm.repeat_days = Number(e.target.value) || 0;
          invalidateAiQuote(sess);
          syncAiFormVisibility(sess);
        }
      }
    },
      el('option', { value: '0', text: 'Run once' }),
      el('option', { value: '1', text: 'Daily (every 1 day)' }),
      el('option', { value: '7', text: 'Weekly (every 7 days)' })
    );
    repeatSelect.value = String(sess.aiForm.repeat_days);

    const runsInput = el('input', {
      id: 'intelAiRuns',
      name: 'runs',
      type: 'number',
      value: String(sess.aiForm.runs),
      attrs: { min: '1', max: '30', step: '1', 'data-intel-ai-runs': '' },
      on: {
        input: e => {
          sess.aiForm.runs = e.target.value;
          invalidateAiQuote(sess);
        }
      }
    });
    const runsField = el('label', { cls: 'intel-field', forId: 'intelAiRuns' },
      'Total runs (1–30)',
      runsInput
    );
    sess.refs.aiRunsField = runsField;

    const quoteBtn = el('button', {
      type: 'submit',
      cls: 'btn sm',
      text: 'Preview AI run',
      attrs: { 'data-intel-action': 'ai-quote' }
    });
    sess.refs.aiQuoteBtn = quoteBtn;

    const quoteHost = el('div');
    sess.refs.aiQuoteHost = quoteHost;

    const form = el('form', {
      attrs: { 'data-intel-ai-form': '' },
      on: {
        submit: e => {
          e.preventDefault();
          e.stopPropagation();
          requestAiQuote(sess);
        }
      }
    },
      el('div', { cls: 'intel-grid-2' },
        el('label', { cls: 'intel-field', forId: 'intelAiAction' }, 'Action', actionSelect),
        el('label', { cls: 'intel-field', forId: 'intelAiContact' }, contactLabelText, contactSelect)
      ),
      el('label', { cls: 'intel-field', forId: 'intelAiObjective' }, 'Objective', objectiveInput),
      el('div', { cls: 'intel-grid-2' },
        el('label', { cls: 'intel-field', forId: 'intelAiRepeat' }, 'Schedule', repeatSelect),
        runsField
      ),
      el('div', { cls: 'intel-form-row' },
        el('small', { cls: 'muted', text: 'Results stay in workspace history. AI never sends messages or outreach.' }),
        quoteBtn
      )
    );

    const composerCard = el('div', { cls: 'intel-card' },
      el('div', { cls: 'intel-card-head' }, el('h3', { text: 'New AI objective' })),
      availNote,
      form,
      quoteHost
    );

    const historyCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'ai-history' } });
    sess.refs.aiHistoryCard = historyCard;

    panel.append(composerCard, historyCard);
    populateContactSelect(contactSelect, sess.aiForm.contact_id, true);
    syncAiFormVisibility(sess);
    return panel;
  }

  function syncAiFormVisibility(sess) {
    const meta = AI_ACTIONS.find(a => a.id === sess.aiForm.action) || AI_ACTIONS[0];
    if (sess.refs.aiContactLabel) {
      sess.refs.aiContactLabel.textContent = meta.requiresContact ? 'Contact (required)' : 'Contact (optional)';
    }
    if (sess.refs.aiRunsField) {
      sess.refs.aiRunsField.hidden = sess.aiForm.repeat_days === 0;
    }
  }

  function invalidateAiQuote(sess) {
    sess.aiQuote = null;
    sess.aiConsent = false;
    clearRetryKey(sess, 'ai_run');
    renderAiQuoteBox(sess);
  }

  function renderAiAvailabilityNote(sess) {
    const host = sess.refs.aiAvail;
    if (!host) return;
    host.replaceChildren();
    const s = sess.summary;
    if (!s) return;
    if (!s.ai_available) {
      host.appendChild(el('div', { cls: 'intel-note spaced' },
        el('span', { text: 'AI provider credentials are not configured on this server. The server operator must configure keys server-side.' })
      ));
    } else if (!s.ai_enabled) {
      host.appendChild(el('div', { cls: 'intel-note spaced' },
        el('span', { text: 'AI runs are currently turned off for this workspace.' }),
        s.can_manage
          ? el('button', {
              type: 'button',
              cls: 'btn sm',
              text: 'Open Usage & settings',
              on: { click: () => switchTab(sess, 'settings') }
            })
          : null
      ));
    }
  }

  function buildAiPayload(sess) {
    const action = sess.aiForm.action;
    const meta = AI_ACTIONS.find(a => a.id === action);
    if (!meta) return { error: 'Choose a valid AI action.' };
    const objective = String(sess.aiForm.objective || '').replace(/\s+/g, ' ').trim();
    if (!objective) return { error: 'Enter a clear objective before previewing.' };
    const contactId = String(sess.aiForm.contact_id || '').trim();
    if (meta.requiresContact && !contactId) {
      return { error: `Select a contact for ${meta.label}.` };
    }
    const repeatDays = [0, 1, 7].includes(Number(sess.aiForm.repeat_days)) ? Number(sess.aiForm.repeat_days) : 0;
    let runs = 1;
    if (repeatDays > 0) {
      const parsed = parseIntInRange(sess.aiForm.runs, 1, 30);
      if (parsed === null) return { error: 'Total runs must be a whole number between 1 and 30.' };
      runs = parsed;
    }
    const payload = { action, objective, repeat_days: repeatDays, runs };
    if (contactId) payload.contact_id = contactId;
    return { payload };
  }

  async function requestAiQuote(sess) {
    if (!guardOrAbort(sess) || sess.mutating) return;
    setFeedback(sess, '', '');
    const { payload, error } = buildAiPayload(sess);
    if (error) {
      setFeedback(sess, '', error);
      return;
    }
    const seq = ++sess.seq.aiQuote;
    sess.aiQuoting = true;
    sess.aiQuote = null;
    sess.aiConsent = false;
    if (sess.refs.aiQuoteBtn) sess.refs.aiQuoteBtn.disabled = true;
    renderAiQuoteBox(sess);
    try {
      const quote = await cmdRead(sess, 'ai_quote', payload);
      if (!isSessionCurrent(sess) || seq !== sess.seq.aiQuote) return;
      sess.aiQuoting = false;
      sess.aiQuote = { payload, quote };
      renderAiQuoteBox(sess);
    } catch (err) {
      if (!isSessionCurrent(sess) || seq !== sess.seq.aiQuote) return;
      sess.aiQuoting = false;
      setFeedback(sess, '', err.message || 'Could not preview AI run.');
      renderAiQuoteBox(sess);
    } finally {
      if (isSessionCurrent(sess) && sess.refs.aiQuoteBtn) sess.refs.aiQuoteBtn.disabled = false;
    }
  }

  async function runAiFromQuote(sess) {
    if (!guardOrAbort(sess) || sess.mutating) return;
    const entry = sess.aiQuote;
    if (!entry?.quote?.available || !entry.quote.quote_id) {
      setFeedback(sess, '', 'Preview the AI objective first.');
      return;
    }
    if (!sess.aiConsent) {
      setFeedback(sess, '', 'Confirm consent before starting this AI run.');
      return;
    }
    sess.mutating = true;
    setFeedback(sess, '', '');
    renderAiQuoteBox(sess);
    try {
      const args = {
        ...entry.payload,
        quote_id: entry.quote.quote_id,
        max_credits: 0
      };
      const res = await cmdWrite(sess, 'ai_run', 'ai_run', args);
      if (!isSessionCurrent(sess)) return;
      sess.aiQuote = null;
      sess.aiConsent = false;
      const msg = 'AI ' + entry.payload.action + ' queued (' + niceWord(res?.status || 'queued') + ').';
      setFeedback(sess, msg, '');
      hostNotify(msg);
      await Promise.all([loadAiHistory(sess), loadSummary(sess, false)]);
    } catch (err) {
      if (!isSessionCurrent(sess)) return;
      setFeedback(sess, '', err.message || 'Could not start AI run.');
    } finally {
      if (isSessionCurrent(sess)) {
        sess.mutating = false;
        syncMutationState(sess);
      }
    }
  }

  function renderAiQuoteBox(sess) {
    const host = sess.refs.aiQuoteHost;
    if (!host) return;
    host.replaceChildren();
    if (sess.aiQuoting) {
      host.appendChild(el('div', { cls: 'intel-loading', text: 'Checking AI availability and remaining UTC month requests…' }));
      return;
    }
    const entry = sess.aiQuote;
    if (!entry) return;
    const q = entry.quote || {};
    const available = Boolean(q.available && q.quote_id);
    const repeat = Number(q.repeat_days || 0);
    const runs = Number(q.runs || 1);
    const sched = repeat === 1
      ? `Daily · ${runs} run${runs === 1 ? '' : 's'}`
      : (repeat === 7 ? `Weekly · ${runs} run${runs === 1 ? '' : 's'}` : 'Run once');

    const consentBox = available
      ? el('label', { cls: 'intel-check', forId: 'intelConsentAi' },
          el('input', {
            id: 'intelConsentAi',
            type: 'checkbox',
            checked: sess.aiConsent,
            disabled: sess.mutating,
            attrs: { 'data-intel-consent': 'ai' },
            on: {
              change: e => {
                sess.aiConsent = e.target.checked;
                renderAiQuoteBox(sess);
              }
            }
          }),
          el('span', { text: 'I approve these requests. My model provider may charge for each run.' })
        )
      : null;

    host.appendChild(el('div', {
      cls: 'intel-quote-box' + (available ? '' : ' unavailable'),
      attrs: { 'data-intel-quote-box': 'ai' }
    },
      el('div', { cls: 'intel-quote-head' },
        el('strong', { text: 'Preview: ' + niceWord(entry.payload.action) }),
        pill(available ? 'Ready' : 'Unavailable', available ? 'ok' : 'warn')
      ),
      q.reason ? el('p', { cls: 'intel-subcopy', text: q.reason }) : null,
      el('div', { cls: 'intel-quote-grid' },
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Total requests' }), el('strong', { text: String(q.total_requests ?? q.requests ?? '—') })),
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Schedule' }), el('strong', { text: sched })),
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Remaining (UTC month)' }), el('strong', { text: q.remaining !== undefined && q.remaining !== null ? String(q.remaining) : '—' })),
        el('div', { cls: 'intel-quote-stat' }, el('small', { text: 'Harksome charge' }), el('strong', { text: 'None (self-hosted)' }))
      ),
      Array.isArray(q.data_fields) ? el('p', { cls: 'intel-subcopy', text: 'Shared with your provider · ' + q.data_fields.map(f => f === 'linkedin_url' ? 'LinkedIn profile URL' : f).join(', ') }) : null,
      q.exceeds_remaining ? el('p', { cls: 'notice', text: 'This schedule exceeds the requests left this month. Later runs will wait for available budget.' }) : null,
      consentBox,
      el('div', { cls: 'intel-quote-actions' },
        el('button', {
          type: 'button',
          cls: 'btn sm',
          text: 'Dismiss',
          disabled: sess.mutating,
          on: { click: () => invalidateAiQuote(sess) }
        }),
        available
          ? el('button', {
              type: 'button',
              cls: 'btn sm pri',
              text: sess.mutating ? 'Running…' : 'Confirm & run',
              disabled: !sess.aiConsent || sess.mutating,
              attrs: { 'data-intel-action': 'ai-run' },
              on: { click: () => runAiFromQuote(sess) }
            })
          : null
      )
    ));
  }

  function renderAiHistory(sess) {
    const card = sess.refs.aiHistoryCard;
    if (!card) return;
    card.replaceChildren();

    const scopeSeg = el('div', { cls: 'intel-seg', attrs: { role: 'group', 'aria-label': 'Filter AI job history' } },
      el('button', {
        type: 'button',
        text: 'All workspace',
        attrs: { 'aria-pressed': String(sess.aiScope === 'all'), 'data-intel-ai-scope': 'all' },
        on: {
          click: () => {
            if (sess.aiScope === 'all') return;
            sess.aiScope = 'all';
            loadAiHistory(sess);
          }
        }
      }),
      el('button', {
        type: 'button',
        text: 'Selected contact',
        disabled: !sess.contactId,
        attrs: { 'aria-pressed': String(sess.aiScope === 'contact'), 'data-intel-ai-scope': 'contact' },
        on: {
          click: () => {
            if (!sess.contactId || sess.aiScope === 'contact') return;
            sess.aiScope = 'contact';
            loadAiHistory(sess);
          }
        }
      })
    );

    card.appendChild(el('div', { cls: 'intel-card-head' },
      el('h3', { text: 'AI history' }),
      scopeSeg
    ));

    if (sess.aiLoading && !sess.aiJobs) {
      card.appendChild(el('div', { cls: 'intel-loading', text: 'Loading AI jobs…' }));
      return;
    }
    if (sess.aiError) {
      card.appendChild(el('div', { cls: 'intel-note danger' }, el('span', { text: sess.aiError })));
      return;
    }

    const jobs = Array.isArray(sess.aiJobs) ? sess.aiJobs : [];
    if (!jobs.length) {
      card.appendChild(el('div', { cls: 'intel-empty', text: 'No AI objectives run yet.' }));
      return;
    }
    const list = el('div', { cls: 'intel-stack', attrs: { 'data-intel-ai-list': '' } });
    for (const job of jobs) list.appendChild(renderJobCard(sess, job, { showContact: true }));
    card.appendChild(list);
  }

  // ---------- Tab 4: Usage & Owner Settings ----------

  function buildSettingsPanel(sess) {
    const panel = el('section', {
      id: 'intel-panel-settings',
      cls: 'intel-panel',
      hidden: true,
      attrs: { role: 'tabpanel', 'aria-labelledby': 'intel-tab-settings', 'data-intel-panel': 'settings' }
    });

    const noticeCard = el('div', { cls: 'intel-card subtle', attrs: { 'data-intel-section': 'byok-notice' } },
      el('div', { cls: 'intel-card-head' },
        el('h3', { text: 'Self-hosted provider requests' }),
        pill('Local only · Operator keys', 'ok')
      ),
      el('p', {
        cls: 'intel-subcopy',
        text: 'AI and enrichment use your own provider accounts. Configure keys on the server. Harksome saves drafts here and never sends them.'
      })
    );

    const metricsCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'usage-metrics' } });
    sess.refs.metricsCard = metricsCard;

    // Owner settings form (kept mounted so unsaved edits aren't lost during polls)
    const makeSwitch = (id, key, title, desc) => {
      const input = el('input', {
        id,
        name: key,
        type: 'checkbox',
        cls: 'intel-switch',
        attrs: { role: 'switch', 'data-intel-setting': key },
        on: {
          change: e => {
            sess.settingsDraft[key] = e.target.checked;
            sess.settingsFormDirty = true;
            clearRetryKey(sess, 'credit_settings');
          }
        }
      });
      sess.refs.settingsInputs[key] = input;
      return el('label', { cls: 'intel-switch-row', forId: id },
        el('span', { cls: 'intel-switch-copy' }, el('strong', { text: title }), el('small', { text: desc })),
        input
      );
    };

    const limitInput = el('input', {
      id: 'intelMonthlyLimit',
      name: 'monthly_limit',
      type: 'number',
      value: '0',
      attrs: { min: '0', max: '10000', step: '1', required: true, 'data-intel-setting': 'monthly_limit' },
      on: {
        input: e => {
          sess.settingsDraft.monthly_limit = e.target.value;
          sess.settingsFormDirty = true;
          clearRetryKey(sess, 'credit_settings');
        }
      }
    });
    sess.refs.settingsInputs.monthly_limit = limitInput;

    const saveBtn = el('button', {
      type: 'submit',
      cls: 'btn sm pri',
      text: 'Save settings',
      attrs: { 'data-intel-action': 'settings-save' }
    });
    sess.refs.settingsSaveBtn = saveBtn;

    const ownerNote = el('div', { attrs: { 'data-intel-owner-note': '' } });
    sess.refs.settingsOwnerNote = ownerNote;

    const settingsForm = el('form', {
      id: 'intelSettingsForm',
      attrs: { 'data-intel-settings-form': '' },
      on: {
        submit: e => {
          e.preventDefault();
          e.stopPropagation();
          saveOwnerSettings(sess);
        }
      }
    },
      el('div', { cls: 'intel-switch-group' },
        makeSwitch('intelAiEnabled', 'ai_enabled', 'Enable AI objectives', 'Allow AI analysis, drafting, strategy, campaign, and newsletter runs in this workspace.'),
        makeSwitch('intelEnrichmentEnabled', 'enrichment_enabled', 'Enable contact enrichment & research', 'Allow contact profile enrichment, research, and weekly watch runs in this workspace.'),
        makeSwitch('intelAiAgents', 'ai_agents', 'Allow connected agents to use AI', 'Separate from workspace AI access. Lets connected MCP agents start AI runs under the monthly limit.'),
        makeSwitch('intelEnrichmentAgents', 'enrichment_agents', 'Allow connected agents to use enrichment', 'Separate from workspace enrichment access. Lets connected MCP agents start enrichment, research, and watch runs.')
      ),
      el('label', { cls: 'intel-field', forId: 'intelMonthlyLimit' },
        'Shared monthly provider request limit (0–10,000 per UTC month)',
        limitInput,
        el('small', { text: 'Shared across AI and enrichment for humans and agents. Set to 0 to pause new requests.' })
      ),
      el('div', { cls: 'intel-form-row' },
        el('small', { cls: 'muted', text: 'All switches start off by default.' }),
        saveBtn
      )
    );
    sess.refs.settingsForm = settingsForm;

    const settingsCard = el('div', { cls: 'intel-card' },
      el('div', { cls: 'intel-card-head' }, el('h3', { text: 'Workspace & agent controls' })),
      ownerNote,
      settingsForm
    );

    const historyCard = el('div', { cls: 'intel-card', attrs: { 'data-intel-section': 'usage-history' } });
    sess.refs.usageHistoryCard = historyCard;

    panel.append(noticeCard, metricsCard, settingsCard, historyCard);
    return panel;
  }

  function renderSettingsData(sess, forceSyncInputs) {
    // Metrics + server readiness
    const mCard = sess.refs.metricsCard;
    if (mCard) {
      mCard.replaceChildren();
      mCard.appendChild(el('div', { cls: 'intel-card-head' }, el('h3', { text: 'Server readiness & UTC month usage' })));

      if (!sess.summary && sess.summaryError) {
        mCard.appendChild(el('div', { cls: 'intel-note danger' }, el('span', { text: sess.summaryError })));
      } else if (!sess.summary) {
        mCard.appendChild(el('div', { cls: 'intel-loading', text: 'Loading usage summary…' }));
      } else {
        const s = sess.summary;
        const limit = Number(s.monthly_limit ?? 0);
        mCard.appendChild(el('p', { cls: 'intel-subcopy', text: s.operator_limit ? 'Server limit · ' + s.operator_limit + ' provider requests per month' : 'The server operator must select this workspace before enabling providers.' }));
        const used = Number(s.used ?? 0);
        const held = Number(s.held ?? 0);
        const rem = Number(s.remaining ?? 0);

        mCard.appendChild(el('div', { cls: 'intel-readiness-grid' },
          el('div', { cls: 'intel-readiness-card', attrs: { 'data-intel-readiness': 'ai' } },
            el('div', { cls: 'intel-item-top' },
              el('strong', { text: 'AI provider (server-side)' }),
              pill(s.ai_available ? 'Configured' : 'Not configured', s.ai_available ? 'ok' : 'warn')
            ),
            el('small', {
              cls: 'muted',
              text: s.ai_available
                ? 'Server-side AI credentials detected.'
                : 'Operator must configure server-side AI credentials.'
            })
          ),
          el('div', { cls: 'intel-readiness-card', attrs: { 'data-intel-readiness': 'enrichment' } },
            el('div', { cls: 'intel-item-top' },
              el('strong', { text: 'Enrichment provider (server-side)' }),
              pill(s.enrichment_available ? 'Configured' : 'Not configured', s.enrichment_available ? 'ok' : 'warn')
            ),
            el('small', {
              cls: 'muted',
              text: s.enrichment_available
                ? 'Server-side enrichment credentials detected.'
                : 'Operator must configure server-side enrichment credentials.'
            })
          )
        ));

        mCard.appendChild(el('div', { cls: 'intel-metrics-grid' },
          el('div', { cls: 'intel-metric', attrs: { 'data-intel-metric': 'used' } }, el('small', { text: 'Used (UTC month)' }), el('strong', { text: String(used) })),
          el('div', { cls: 'intel-metric', attrs: { 'data-intel-metric': 'held' } }, el('small', { text: 'Held (running)' }), el('strong', { text: String(held) })),
          el('div', { cls: 'intel-metric', attrs: { 'data-intel-metric': 'remaining' } }, el('small', { text: 'Remaining' }), el('strong', { text: String(rem) })),
          el('div', { cls: 'intel-metric', attrs: { 'data-intel-metric': 'monthly_limit' } }, el('small', { text: 'Monthly limit' }), el('strong', { text: String(limit) }))
        ));

        if (limit > 0) {
          mCard.appendChild(el('progress', {
            cls: 'intel-progress',
            attrs: {
              'aria-label': 'Monthly provider request usage',
              max: String(limit),
              value: String(Math.min(limit, Math.max(0, used + held)))
            }
          }));
        }
      }
    }

    // Owner settings form state
    const canManage = Boolean(sess.summary?.can_manage);
    if (sess.refs.settingsOwnerNote) {
      sess.refs.settingsOwnerNote.replaceChildren();
      if (sess.summary && !canManage) {
        sess.refs.settingsOwnerNote.appendChild(el('div', { cls: 'intel-note info spaced' },
          el('span', { text: 'Read-only view. Only workspace owners can update Intelligence controls and monthly request limits.' })
        ));
      }
    }

    const inputs = sess.refs.settingsInputs;
    for (const key of ['ai_enabled', 'enrichment_enabled', 'ai_agents', 'enrichment_agents']) {
      const inp = inputs[key];
      if (!inp) continue;
      if (forceSyncInputs || !sess.settingsFormDirty) inp.checked = Boolean(sess.settingsDraft[key]);
      inp.disabled = !sess.summary || !canManage || sess.mutating;
    }
    if (inputs.monthly_limit) {
      if (forceSyncInputs || !sess.settingsFormDirty) inputs.monthly_limit.value = String(sess.settingsDraft.monthly_limit ?? '0');
      inputs.monthly_limit.max = String(sess.summary?.operator_limit ?? 0);
      inputs.monthly_limit.disabled = !sess.summary || !canManage || sess.mutating;
    }
    if (sess.refs.settingsSaveBtn) {
      sess.refs.settingsSaveBtn.hidden = Boolean(sess.summary && !canManage);
      sess.refs.settingsSaveBtn.disabled = !sess.summary || !canManage || sess.mutating;
      sess.refs.settingsSaveBtn.textContent = sess.mutating ? 'Saving…' : 'Save settings';
    }

    renderSettingsHistory(sess);
  }

  function renderSettingsHistory(sess) {
    const hCard = sess.refs.usageHistoryCard;
    if (!hCard) return;
    hCard.replaceChildren();
    hCard.appendChild(el('div', { cls: 'intel-card-head' }, el('h3', { text: 'Recent provider request history' })));

    const hist = Array.isArray(sess.summary?.history) ? sess.summary.history : [];
    if (!sess.summary) {
      hCard.appendChild(el('div', { cls: 'intel-loading', text: 'Loading history…' }));
      return;
    }
    if (!hist.length) {
      hCard.appendChild(el('div', { cls: 'intel-empty', text: 'No AI or enrichment requests recorded yet.' }));
      return;
    }
    const list = el('div', { cls: 'intel-stack', attrs: { 'data-intel-usage-history-list': '' } });
    for (const job of hist) list.appendChild(renderJobCard(sess, job, { showContact: true }));
    hCard.appendChild(list);
  }

  async function saveOwnerSettings(sess) {
    if (!guardOrAbort(sess) || sess.mutating) return;
    if (!sess.summary?.can_manage) {
      setFeedback(sess, '', 'Only workspace owners can save Intelligence settings.');
      return;
    }
    const limit = parseIntInRange(sess.settingsDraft.monthly_limit, 0, 10000);
    if (limit === null) {
      setFeedback(sess, '', 'Monthly limit must be a whole number from 0 to 10,000.');
      return;
    }
    const args = {
      ai_enabled: Boolean(sess.settingsDraft.ai_enabled),
      enrichment_enabled: Boolean(sess.settingsDraft.enrichment_enabled),
      ai_agents: Boolean(sess.settingsDraft.ai_agents),
      enrichment_agents: Boolean(sess.settingsDraft.enrichment_agents),
      monthly_limit: limit
    };
    sess.mutating = true;
    setFeedback(sess, '', '');
    renderSettingsData(sess, false);
    try {
      await cmdWrite(sess, 'credit_settings', 'credit_settings', args);
      if (!isSessionCurrent(sess)) return;
      sess.settingsFormDirty = false;
      setFeedback(sess, 'Intelligence settings saved.', '');
      hostNotify('Intelligence settings saved.');
      await loadSummary(sess, true);
    } catch (err) {
      if (!isSessionCurrent(sess)) return;
      setFeedback(sess, '', err.message || 'Could not save settings.');
    } finally {
      if (isSessionCurrent(sess)) {
        sess.mutating = false;
        syncMutationState(sess);
      }
    }
  }

  // ---------- Entry point: globalThis.openIntelligence(contactId='') ----------

  function resolveInitialState(arg, opts) {
    let rawContact = '';
    let requestedTab = '';
    if (arg && typeof arg === 'object') {
      rawContact = String(arg.contactId || arg.contact_id || '').trim();
      requestedTab = String(arg.tab || '').trim().toLowerCase();
    } else {
      rawContact = String(arg || '').trim();
    }
    if (opts && typeof opts === 'object' && opts.tab) {
      requestedTab = String(opts.tab).trim().toLowerCase();
    }

    // Allow tab shortcuts like openIntelligence('settings') when not a real contact ID.
    if (!requestedTab && rawContact && !hostContactById(rawContact)) {
      const lowered = rawContact.toLowerCase();
      if (lowered === 'usage' || lowered === 'settings') {
        requestedTab = 'settings';
        rawContact = '';
      } else if (TAB_IDS.has(lowered)) {
        requestedTab = lowered;
        rawContact = '';
      }
    }

    const fallbackContact = rawContact || getSelectedPersonId() || hostContacts()[0]?.id || '';
    let initialTab = requestedTab;
    if (!TAB_IDS.has(initialTab)) {
      if (rawContact) initialTab = 'contact';
      else if (getCurrentPage() === 'Settings') initialTab = 'settings';
      else initialTab = 'prospects';
    }
    return { initialTab, contactId: fallbackContact };
  }

  function openIntelligence(contactId = '', opts = undefined) {
    const snap = getS();
    const tok = getToken();
    if (!snap && !tok) {
      hostNotify('Sign in to a workspace before opening Intelligence.', true);
      return;
    }

    teardownSession();
    bindPopCloseOnce();

    const { initialTab, contactId: resolvedContact } = resolveInitialState(contactId, opts);
    const gen = ++dialogGeneration;

    hostOpenDialog('Intelligence', '<div id="intelRoot" class="intel-root" data-intel-dialog></div>');
    const box = document.getElementById('pop');
    const root = document.getElementById('intelRoot');
    if (!box || !root) return;
    box.classList.add('intel-dialog');

    const sess = {
      gen,
      workspaceId: snap?.workspace_id || getSelectedWorkspace(),
      token: tok,
      activeTab: initialTab,
      contactId: resolvedContact,
      contactLoadedId: '',
      mutating: false,
      cancellingId: '',
      statusText: '',
      errorText: '',
      summary: null,
      summaryError: '',
      contactData: null,
      contactLoading: false,
      contactError: '',
      contactSignalFilter: 'all',
      linkedinKind: 'posts',
      linkedinItems: null,
      linkedinLoading: false,
      linkedinError: '',
      linkedinContactId: '',
      linkedinFetchedExplicitly: false,
      intelForm: { action: 'enrich', include_linkedin: false, runs: 4 },
      intelQuoting: false,
      intelQuote: null,
      intelConsent: false,
      prospects: null,
      prospectsLoading: false,
      prospectsError: '',
      fit: null,
      fitInputValue: '',
      fitDirty: false,
      signalFeed: null,
      feedFilter: 'all',
      aiForm: { action: 'analyze', contact_id: resolvedContact, objective: '', repeat_days: 0, runs: 4 },
      aiContactTouched: false,
      aiQuoting: false,
      aiQuote: null,
      aiConsent: false,
      aiScope: 'all',
      aiJobs: null,
      aiLoading: false,
      aiError: '',
      settingsDraft: { ai_enabled: false, enrichment_enabled: false, ai_agents: false, enrichment_agents: false, monthly_limit: '0' },
      settingsFormDirty: false,
      retryKeys: new Map(),
      seq: { summary: 0, contact: 0, linkedin: 0, prospects: 0, ai: 0, intelQuote: 0, aiQuote: 0 },
      refs: { panels: {}, settingsInputs: {} }
    };
    activeSession = sess;

    const banner = el('div', { cls: 'intel-banner', attrs: { 'data-intel-banner': '' } });
    const tablist = el('div', {
      cls: 'intel-tablist',
      attrs: { role: 'tablist', 'aria-label': 'Intelligence sections', 'data-intel-tablist': '' }
    });
    const statusEl = el('div', { cls: 'intel-status-msg', attrs: { role: 'status', 'aria-live': 'polite', 'data-intel-status': '' } });
    const errorEl = el('div', { cls: 'intel-error-msg', attrs: { role: 'alert', 'aria-live': 'assertive', 'data-intel-error': '' } });
    const feedback = el('div', { cls: 'intel-feedback' }, statusEl, errorEl);

    sess.refs.banner = banner;
    sess.refs.tablist = tablist;
    sess.refs.status = statusEl;
    sess.refs.error = errorEl;

    const contactPanel = buildContactPanel(sess);
    const prospectsPanel = buildProspectsPanel(sess);
    const aiPanel = buildAiPanel(sess);
    const settingsPanel = buildSettingsPanel(sess);
    sess.refs.panels = {
      contact: contactPanel,
      prospects: prospectsPanel,
      ai: aiPanel,
      settings: settingsPanel
    };

    const body = el('div', { cls: 'intel-body' }, contactPanel, prospectsPanel, aiPanel, settingsPanel);
    root.replaceChildren(banner, tablist, feedback, body);

    renderBanner(sess);
    renderTabs(sess);
    renderSettingsData(sess, true);

    // Move focus to the active tab for accessible keyboard flow
    document.getElementById('intel-tab-' + initialTab)?.focus();

    // Load shared usage summary + initial tab data
    loadSummary(sess, true);
    if (initialTab === 'contact') {
      if (sess.contactId) {
        sess.contactLoadedId = sess.contactId;
        loadContactIntel(sess, sess.contactId);
      } else {
        renderContactData(sess);
      }
    } else if (initialTab === 'prospects') {
      loadProspectsTab(sess, true);
    } else if (initialTab === 'ai') {
      loadAiHistory(sess);
    }
  }

  globalThis.openIntelligence = openIntelligence;
})();
