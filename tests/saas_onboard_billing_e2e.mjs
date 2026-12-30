#!/usr/bin/env node
/**
 * Headless Chrome E2E verification for Harksome SaaS Release 1 UI:
 * - Serves real bundled web/index.html + (tenants.js, mandates.js, app.js) +
 *   (app.css, tenants.css, mandates.css) over 127.0.0.1 loopback with strict CSP.
 * - Strictly fictional fixtures, zero external network calls, real outreach & live charges OFF.
 * - Verifies:
 *   1. Direct & Agency guided first workspace path (MCP config snippets, one-time token wipe,
 *      safe sample import via existing contact_create hook, simulation approval walkthrough).
 *   2. Improved member invites (role descriptions, owner-only Admin gate, optional display name,
 *      inline role change, two-step revoke confirmation, re-invite) and two-party client handoffs
 *      (admin candidate picker, impact summary, pending receipt, recipient two-step acceptance).
 *   3. Plan comparison & billing modes (unconfigured / test / live ONLY when backend reports it,
 *      no invented dollar prices — Contact us or configured values, safe URL validation,
 *      active-subscription portal routing, checkout/portal return URL handling without granting
 *      access client-side, trial expiry/past_due/limit handling, failure recovery).
 *   4. Scoped mandates enhancements (0-agent guided setup, MCP reference, read-only risk filters
 *      with zero prechecks, inactive-subscription grant lock preserving revoke safety).
 *   5. Mobile accessibility (390x844 zero horizontal overflow) and MCP parity static guard.
 */

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { serveBrandAsset } from './brand_assets.mjs';

const __dirname = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(__dirname, '..');
const WEB_DIR = join(REPO_ROOT, 'web');
const CHROME_BIN = process.env.CHROME_BIN || 'google-chrome';

const INDEX_HTML = readFileSync(join(WEB_DIR, 'index.html'), 'utf8');
const TENANTS_JS = readFileSync(join(WEB_DIR, 'tenants.js'), 'utf8');
const MANDATES_JS = readFileSync(join(WEB_DIR, 'mandates.js'), 'utf8');
const APP_JS = readFileSync(join(WEB_DIR, 'app.js'), 'utf8');
const APP_CSS = readFileSync(join(WEB_DIR, 'app.css'), 'utf8');
const TENANTS_CSS = readFileSync(join(WEB_DIR, 'tenants.css'), 'utf8');
const MANDATES_CSS = readFileSync(join(WEB_DIR, 'mandates.css'), 'utf8');

const BUNDLED_JS = [TENANTS_JS, MANDATES_JS, APP_JS].join('\n;\n');
const BUNDLED_CSS = [APP_CSS, TENANTS_CSS, MANDATES_CSS].join('\n');

const TOKEN = 'fictional-owner-token-saas-onboard-test';
const CSP_HEADER =
  "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; manifest-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";

const sleep = ms => new Promise(r => setTimeout(r, ms));
const uid = () => crypto.randomUUID();

function createMockBackend() {
  const wsPrimaryId = '11111111-1111-4111-8111-111111111111';
  const orgId = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
  const ownerActorId = '22222222-2222-4222-8222-222222222222';
  const futureTrial = new Date(Date.now() + 10 * 86400 * 1000).toISOString();

  const recorded = {
    tenants: [],
    commands: [],
    mandates: []
  };

  const state = {
    workspace_id: wsPrimaryId,
    workspace: 'Solstice Direct',
    actor_id: ownerActorId,
    actor: 'Founder',
    simulation: {
      unipile_v2: false,
      mode: 'simulation',
      external_delivery: false,
      live_senders: 0,
      reply_ingestion: 'not_connected',
      worker_dispatch: 'ready'
    },
    contacts: [],
    records: [],
    goals: [],
    agents: [],
    senders: [],
    audiences: [],
    campaigns: [],
    plans: [],
    editions: [],
    actions: [],
    events: [],
    prompts: [],
    wakeups: [],
    delivery_issues: [],
    tenant: {
      current: wsPrimaryId,
      email: 'founder@solstice.invalid',
      role: 'owner',
      active: true,
      platform_admin: false,
      workspaces: [
        {
          id: wsPrimaryId,
          name: 'Solstice Direct',
          organization_id: orgId,
          organization: 'Solstice Direct',
          kind: 'direct',
          role: 'owner',
          contacts: 0,
          campaigns: 0,
          pending: 0,
          replies: 0,
          brand: {}
        }
      ],
      members: [
        { email: 'founder@solstice.invalid', role: 'owner', enabled: true }
      ],
      organization: {
        id: orgId,
        name: 'Solstice Direct',
        kind: 'direct',
        plan: 'trial',
        status: 'trialing',
        trial_ends_at: futureTrial,
        owner: true
      },
      usage: { workspaces: 1, seats: 1, contacts: 0, emails: 0, api_calls: 0 },
      limits: { workspaces: 3, seats: 10, contacts: 1000 },
      billing: {
        mode: 'unconfigured',
        customer: false,
        plan: 'trial',
        status: 'trialing',
        trial_ends_at: futureTrial,
        subscription_status: null,
        cancel_at_period_end: false,
        current_period_end: null
      }
    }
  };

  let pendingTransfers = [];
  let checkoutResponse = null;
  let portalResponse = null;
  let mandateGrants = [];
  const mandateOps = [
    'console_snapshot',
    'tenant_context',
    'owner_contact_update',
    'owner_plan_decide',
    'owner_grant_revoke'
  ];

  function mutate(fn) {
    fn(state, {
      setTransfers(items) { pendingTransfers = items; },
      setCheckoutResponse(fnOrObj) { checkoutResponse = fnOrObj; },
      setPortalResponse(fnOrObj) { portalResponse = fnOrObj; },
      setMandateGrants(items) { mandateGrants = items; }
    });
  }

  function handleTenantAction(body) {
    recorded.tenants.push(body);
    const action = body.action;
    const t = state.tenant;

    if (action === 'inbox') {
      return { ok: true, data: { items: [] } };
    }
    if (action === 'transfers') {
      return { ok: true, data: { items: pendingTransfers } };
    }
    if (action === 'create_workspace') {
      const id = uid();
      t.workspaces.push({
        id,
        name: body.name,
        organization_id: t.organization.id,
        organization: t.organization.name,
        kind: t.organization.kind,
        role: 'owner',
        contacts: 0,
        campaigns: 0,
        pending: 0,
        replies: 0,
        brand: {}
      });
      t.usage.workspaces = t.workspaces.length;
      return { ok: true, data: { id } };
    }
    if (action === 'agent_create') {
      const id = uid();
      const token = 'cmt_fictional_one_time_token_' + id.replace(/-/g, '').slice(0, 16);
      state.agents.push({
        id,
        name: body.name,
        enabled: true,
        can_write: false,
        can_publish: false,
        send_mode: 'deny',
        autonomy_mode: 'review',
        administered_by: [],
        administers: []
      });
      return { ok: true, data: { id, name: body.name, token } };
    }
    if (action === 'invite') {
      const email = String(body.email || '').toLowerCase();
      const role = body.role;
      const existing = t.members.find(m => m.email.toLowerCase() === email);
      let reinvited = false;
      if (existing) {
        reinvited = existing.enabled === false;
        existing.role = role;
        existing.enabled = true;
      } else {
        t.members.push({ email, role, enabled: true });
      }
      t.usage.seats = t.members.filter(m => m.enabled).length;
      return { ok: true, data: { email, role, enabled: true, reinvited } };
    }
    if (action === 'revoke') {
      const email = String(body.email || '').toLowerCase();
      const existing = t.members.find(m => m.email.toLowerCase() === email);
      if (existing) existing.enabled = false;
      t.usage.seats = t.members.filter(m => m.enabled).length;
      return { ok: true, data: { email, enabled: false } };
    }
    if (action === 'transfer') {
      const expiresAt = new Date(Date.now() + 7 * 86400 * 1000).toISOString();
      const id = uid();
      const curWs = t.workspaces.find(w => w.id === t.current) || t.workspaces[0];
      return {
        ok: true,
        data: { id, workspace: curWs.name, email: body.email, status: 'pending', expires_at: expiresAt }
      };
    }
    if (action === 'accept_transfer') {
      pendingTransfers = pendingTransfers.filter(x => x.id !== body.id);
      return { ok: true, data: { workspace_id: t.current, accepted: true } };
    }
    if (action === 'checkout') {
      if (typeof checkoutResponse === 'function') return checkoutResponse(body);
      if (checkoutResponse) return checkoutResponse;
      return { ok: true, data: { url: 'https://checkout.stripe.com/c/pay/cs_test_fictional_123' } };
    }
    if (action === 'portal') {
      if (typeof portalResponse === 'function') return portalResponse(body);
      if (portalResponse) return portalResponse;
      return { ok: true, data: { url: 'https://billing.stripe.com/p/session/test_fictional_456' } };
    }
    return { ok: false, status: 400, error: 'Unsupported action: ' + action };
  }

  function handleCommand(body) {
    recorded.commands.push(body);
    if (body.name === 'contact_create') {
      const a = body.arguments || {};
      const id = uid();
      state.contacts.push({
        id,
        name: a.name,
        email: a.email,
        company: a.company,
        notes: a.notes,
        version: 1,
        suppressed: false,
        updated_at: new Date().toISOString(),
        topics: [],
        subscriptions: [],
        addresses: {}
      });
      const curWs = state.tenant.workspaces.find(w => w.id === state.tenant.current);
      if (curWs) curWs.contacts = state.contacts.length;
      state.tenant.usage.contacts = state.contacts.length;
      return { ok: true, data: { id } };
    }
    return { ok: false, status: 400, error: 'Unsupported command: ' + body.name };
  }

  function handleMandates(body) {
    recorded.mandates.push(body);
    if (body.action === 'list') {
      return { ok: true, data: { operations: mandateOps, grants: mandateGrants } };
    }
    if (body.action === 'replace' || body.action === 'grant') {
      mandateGrants = mandateGrants.filter(g => g.agent_id !== body.agent_id);
      mandateGrants.push({
        agent_id: body.agent_id,
        operations: body.operations,
        expires_at: body.expires_at,
        granted_by: state.tenant.email
      });
      return { ok: true, data: { operations: mandateOps, grants: mandateGrants } };
    }
    if (body.action === 'revoke') {
      mandateGrants = mandateGrants.filter(g => g.agent_id !== body.agent_id);
      return { ok: true, data: { operations: mandateOps, grants: mandateGrants } };
    }
    return { ok: false, status: 400, error: 'Unsupported mandate action' };
  }

  return { state, recorded, mutate, handleTenantAction, handleCommand, handleMandates };
}

function startServer(mock) {
  return new Promise(resolveServer => {
    const server = createServer((req, res) => {
      const url = new URL(req.url, 'http://127.0.0.1');
      const path = url.pathname;
      const baseHeaders = {
        'Cache-Control': 'no-store',
        'X-Content-Type-Options': 'nosniff',
        'Content-Security-Policy': CSP_HEADER
      };

      if (req.method === 'GET' && serveBrandAsset(path, res, baseHeaders)) return;

      if (req.method === 'GET' && path === '/') {
        res.writeHead(200, { ...baseHeaders, 'Content-Type': 'text/html; charset=utf-8' });
        res.end(INDEX_HTML);
        return;
      }
      if (req.method === 'GET' && path === '/app.js') {
        res.writeHead(200, { ...baseHeaders, 'Content-Type': 'text/javascript; charset=utf-8' });
        res.end(BUNDLED_JS);
        return;
      }
      if (req.method === 'GET' && path === '/app.css') {
        res.writeHead(200, { ...baseHeaders, 'Content-Type': 'text/css; charset=utf-8' });
        res.end(BUNDLED_CSS);
        return;
      }
      if (req.method === 'GET' && path === '/auth/config') {
        res.writeHead(200, { ...baseHeaders, 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ enabled: false, signed_in: false, signup: false }));
        return;
      }
      if (req.method === 'GET' && path === '/api/console/state') {
        if (req.headers.authorization !== 'Bearer ' + TOKEN) {
          res.writeHead(401, { ...baseHeaders, 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ error: 'Unauthorized' }));
          return;
        }
        res.writeHead(200, { ...baseHeaders, 'Content-Type': 'application/json' });
        res.end(JSON.stringify(mock.state));
        return;
      }

      if (req.method === 'POST' && ['/api/tenants', '/api/command', '/api/mandates'].includes(path)) {
        if (req.headers.authorization !== 'Bearer ' + TOKEN) {
          res.writeHead(401, { ...baseHeaders, 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ error: 'Unauthorized' }));
          return;
        }
        let raw = '';
        req.on('data', chunk => { raw += chunk; });
        req.on('end', () => {
          let body = {};
          try { body = JSON.parse(raw || '{}'); } catch {}
          const out = path === '/api/tenants'
            ? mock.handleTenantAction(body)
            : path === '/api/command'
              ? mock.handleCommand(body)
              : mock.handleMandates(body);
          if (out.ok) {
            res.writeHead(200, { ...baseHeaders, 'Content-Type': 'application/json' });
            res.end(JSON.stringify(out.data));
          } else {
            res.writeHead(out.status || 400, { ...baseHeaders, 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ error: out.error || 'Request failed' }));
          }
        });
        return;
      }

      res.writeHead(404, baseHeaders);
      res.end('Not found');
    });
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolveServer({ server, origin: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function launchChrome() {
  const userDataDir = mkdtempSync(join(tmpdir(), 'harksome-saas-e2e-'));
  const proc = spawn(
    CHROME_BIN,
    [
      '--headless=new',
      '--no-sandbox',
      '--disable-gpu',
      '--disable-dev-shm-usage',
      '--remote-debugging-port=0',
      `--user-data-dir=${userDataDir}`,
      '--window-size=1280,900',
      'about:blank'
    ],
    { stdio: ['ignore', 'pipe', 'pipe'] }
  );

  let stderr = '';
  const wsUrl = await new Promise((resolveWs, rejectWs) => {
    const timer = setTimeout(() => rejectWs(new Error('Chrome did not expose DevTools WS:\n' + stderr)), 15000);
    proc.stderr.on('data', chunk => {
      stderr += chunk.toString('utf8');
      const m = /DevTools listening on (ws:\/\/\S+)/.exec(stderr);
      if (m) {
        clearTimeout(timer);
        resolveWs(m[1]);
      }
    });
    proc.once('exit', code => {
      clearTimeout(timer);
      rejectWs(new Error(`Chrome exited early (${code}):\n${stderr}`));
    });
  });

  const base = wsUrl.replace(/^ws:/, 'http:').replace(/\/devtools\/.*$/, '');
  const pages = await fetch(base + '/json/list').then(r => r.json());
  const pageTarget = pages.find(t => t.type === 'page');
  assert.ok(pageTarget?.webSocketDebuggerUrl, 'Found Chrome page target');

  const ws = new WebSocket(pageTarget.webSocketDebuggerUrl);
  await new Promise((ok, bad) => {
    ws.addEventListener('open', ok, { once: true });
    ws.addEventListener('error', bad, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const errors = [];

  ws.addEventListener('message', ev => {
    const msg = JSON.parse(String(ev.data));
    if (msg.id && pending.has(msg.id)) {
      const { resolve: ok, reject: bad } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) bad(new Error(msg.error.message));
      else ok(msg.result);
    } else if (msg.method === 'Runtime.exceptionThrown') {
      errors.push('Page exception: ' + JSON.stringify(msg.params?.exceptionDetails));
    } else if (msg.method === 'Log.entryAdded' && msg.params?.entry?.level === 'error') {
      const text = String(msg.params.entry.text || '');
      if (!/status of 400 \(Bad Request\)/.test(text)) {
        errors.push('Console error: ' + text);
      }
    }
  });

  const send = (method, params = {}) => new Promise((ok, bad) => {
    const id = nextId++;
    pending.set(id, { resolve: ok, reject: bad });
    ws.send(JSON.stringify({ id, method, params }));
  });

  await send('Page.enable');
  await send('Runtime.enable');
  await send('Log.enable');

  async function evaluate(expr) {
    const res = await send('Runtime.evaluate', {
      expression: expr,
      awaitPromise: true,
      returnByValue: true
    });
    if (res.exceptionDetails) {
      throw new Error('Eval failed: ' + (res.exceptionDetails.exception?.description || res.exceptionDetails.text));
    }
    return res.result?.value;
  }

  async function waitFor(expr, label, timeoutMs = 8000) {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (await evaluate(`Boolean(${expr})`)) return;
      await sleep(40);
    }
    throw new Error(`Timed out waiting for: ${label}`);
  }

  async function goto(url) {
    await send('Page.navigate', { url });
    await waitFor('document.readyState === "complete"', 'page load ' + url);
  }

  async function setViewport(width, height, mobile) {
    await send('Emulation.setDeviceMetricsOverride', {
      width,
      height,
      deviceScaleFactor: mobile ? 2 : 1,
      mobile
    });
  }

  async function click(selector) {
    await waitFor(`!!document.querySelector(${JSON.stringify(selector)})`, 'clickable ' + selector);
    const ok = await evaluate(`(() => {
      const el = document.querySelector(${JSON.stringify(selector)});
      if (!el || el.disabled) return false;
      el.scrollIntoView({ block: 'center', inline: 'nearest' });
      el.click();
      return true;
    })()`);
    assert.equal(ok, true, 'Failed to click ' + selector);
  }

  async function type(selector, value) {
    await waitFor(`!!document.querySelector(${JSON.stringify(selector)})`, 'input ' + selector);
    await evaluate(`(() => {
      const el = document.querySelector(${JSON.stringify(selector)});
      el.focus();
      el.value = ${JSON.stringify(value)};
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
    })()`);
  }

  async function close() {
    try { ws.close(); } catch {}
    try { proc.kill('SIGTERM'); } catch {}
    await sleep(100);
    try { proc.kill('SIGKILL'); } catch {}
    rmSync(userDataDir, { recursive: true, force: true });
  }

  return { evaluate, waitFor, goto, setViewport, click, type, close, errors };
}

function checkStaticMcpParityContract() {
  // Mirrors tests/mcp_parity.py regex guard so we never introduce unmapped tenant/command calls.
  const tenantCalls = new Set([...TENANTS_JS.matchAll(/(?:tenantCall|invokeCall)\(\s*['"]([a-z_]+)/g)].map(m => m[1]));
  const allowedTenantActions = new Set([
    'inbox', 'create_workspace', 'brand', 'invite', 'revoke', 'agent_create',
    'transfers', 'transfer', 'accept_transfer', 'checkout', 'portal', 'platform'
  ]);
  for (const act of tenantCalls) {
    assert.ok(allowedTenantActions.has(act), `Unexpected tenant invokeCall action in web/tenants.js: ${act}`);
  }
  const cmdCalls = [...TENANTS_JS.matchAll(/(?:sendCommand\(\s*|\/api\/command['"],\s*\{\s*name:\s*)['"]([a-z_]+)/g)].map(m => m[1]);
  assert.equal(cmdCalls.length, 0, 'web/tenants.js should use exposed runCommand hook instead of raw sendCommand calls');
  const consoleEndpoints = [...TENANTS_JS.matchAll(/\/api\/console\/([a-z-]+)/g)].map(m => m[1]);
  assert.equal(consoleEndpoints.length, 0, 'web/tenants.js must not add unmapped /api/console endpoints');
}

async function run() {
  checkStaticMcpParityContract();

  const mock = createMockBackend();
  const { server, origin } = await startServer(mock);
  const browser = await launchChrome();

  try {
    // Sign in with fictional owner token on Direct trial workspace
    await browser.setViewport(1280, 900, false);
    await browser.goto(origin + '/#' + TOKEN);
    await browser.waitFor('document.getElementById("ctSideTrigger")?.offsetWidth > 0', 'workspace switcher mounted');

    // ---------- 1. Direct Owner Guided First Workspace Path ----------
    await browser.waitFor('document.getElementById("ctOnboardStrip")?.offsetWidth > 0', 'Inbox onboarding strip shown');
    const stripText = await browser.evaluate('document.getElementById("ctOnboardStrip").textContent');
    assert.ok(stripText.includes('First workspace guide') && stripText.includes('0 of 3 ready'), 'Direct guide progress displayed');

    await browser.click('#ctOnboardStrip [data-ct-strip="openSetup"]');
    await browser.waitFor('document.getElementById("ctOverlay")?.offsetWidth > 0', 'Overlay opened on Get started tab');
    assert.equal(await browser.evaluate('window.cometTenants.getActiveTab()'), 'setup', 'Active tab is setup');

    const setupInit = await browser.evaluate('window.cometTenants.getOnboardingState()');
    assert.equal(setupInit.kind, 'direct');
    assert.equal(setupInit.totalCount, 3);
    assert.equal(setupInit.completedCount, 0);

    // Verify MCP endpoint & snippet toggles
    const panelStep1 = await browser.evaluate('document.getElementById("ctPanel").innerText');
    assert.ok(panelStep1.includes(origin + '/mcp'), 'MCP endpoint shown');
    assert.ok(panelStep1.includes('11111111-1111-4111-8111-111111111111'), 'Workspace ID shown');
    assert.ok(panelStep1.includes('Simulation only'), 'Simulation posture clearly displayed');

    await browser.click('[data-ct-action="setupSnippetMode"][data-ct-val="oauth"]');
    assert.ok((await browser.evaluate('document.querySelector(".ct-code-block").innerText')).includes('/.well-known/oauth-protected-resource/mcp'), 'OAuth discovery snippet shown');
    await browser.click('[data-ct-action="setupSnippetMode"][data-ct-val="verify"]');
    assert.ok((await browser.evaluate('document.querySelector(".ct-code-block").innerText')).includes('capabilities('), 'Verify snippet shown');
    await browser.click('[data-ct-action="setupSnippetMode"][data-ct-val="mcp"]');

    // Create scoped agent right inside Step 1 & verify one-time secret lifecycle
    await browser.type('#ctSetupAgentName', 'Solstice Copilot');
    await browser.click('[data-ct-form="setupCreateAgent"] button[type="submit"]');
    await browser.waitFor('!!document.querySelector(".ct-secret code")', 'One-time agent token revealed in setup');
    const createdToken = await browser.evaluate('document.querySelector(".ct-secret code").textContent');
    assert.ok(createdToken.startsWith('cmt_fictional_one_time_token_'), 'Expected fictional agent token');
    assert.ok((await browser.evaluate('document.querySelector(".ct-code-block").innerText')).includes(createdToken), 'Token injected into live snippet while revealed');
    await browser.click('[data-ct-action="dismissAgentToken"]');
    await browser.waitFor('!document.querySelector(".ct-secret")', 'Secret dismissed');
    assert.equal((await browser.evaluate('document.querySelector(".ct-code-block").innerText')).includes(createdToken), false, 'One-time token wiped from snippet after dismiss');

    // Configure integrator runCommand hook & run safe fictional sample import
    await browser.evaluate(`(() => {
      window.cometTenants.configure({
        runCommand: async (name, args) => {
          const r = await fetch('/api/command', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ${TOKEN}' },
            body: JSON.stringify({ name, arguments: args })
          });
          const j = await r.json();
          if (!r.ok) throw new Error(j.error || 'Command failed');
          return j;
        },
        refresh: () => document.querySelector('[data-do="refreshNow"]')?.click()
      });
    })()`);
    await browser.click('[data-ct-action="runSampleImport"]');
    await browser.waitFor('document.getElementById("ctPanel").innerText.includes("Added 3 fictional sample contacts")', 'Sample contacts inserted');
    assert.equal(mock.recorded.commands.filter(c => c.name === 'contact_create').length, 3, 'Three safe contact_create commands issued');
    assert.ok(mock.state.contacts.every(c => c.email.endsWith('.invalid')), 'All sample contacts use fictional .invalid emails');

    const setupAfterSample = await browser.evaluate('window.cometTenants.getOnboardingState()');
    assert.equal(setupAfterSample.completedCount, 2, 'Agent + contacts steps completed');

    // Verify simulation approval steps are clearly explained
    const simStepText = await browser.evaluate('document.querySelector("[data-ct-step=approve_simulation]").innerText');
    assert.ok(simStepText.includes('plan_preview') && simStepText.includes('Approve simulation') && simStepText.includes('inbound_record'), 'Simulation approval steps present');

    // ---------- 2. Plan Comparison & Unconfigured Billing (No Invented Prices!) ----------
    await browser.click('#ctTab-billing');
    await browser.waitFor('document.querySelector("[data-ct-billing-mode=unconfigured]")', 'Unconfigured billing badge shown');
    const unconfText = await browser.evaluate('document.getElementById("ctPanel").innerText');
    assert.ok(['One Company', '$99', '$499'].every(label => unconfText.includes(label)), 'Published plans appear without activating checkout');
    assert.ok(unconfText.includes('No active payments are enabled'), 'No active payments disclaimer visible');
    assert.equal(await browser.evaluate('document.querySelectorAll("[data-ct-action=checkout]").length'), 0, 'No checkout buttons when unconfigured');
    assert.equal(await browser.evaluate('document.querySelectorAll("[data-ct-action=portal]").length'), 0, 'No portal buttons when unconfigured');

    assert.equal(await browser.evaluate('document.querySelector("[data-ct-plan-card=agency] [data-ct-action=contactSupport]")?.dataset.ctTopic'), 'agency', 'Disabled checkout offers an in-app question');
    // Verify host hooks CANNOT spoof live mode when backend reports unconfigured
    await browser.evaluate(`window.cometTenants.configure({ billing: { mode: 'live', contactUrl: 'javascript:alert(1)' } })`);
    assert.ok(await browser.evaluate('!!document.querySelector("[data-ct-billing-mode=unconfigured]")'), 'Hooks cannot override backend billing.mode');
    assert.equal(await browser.evaluate('!!document.querySelector("a[href^=javascript]")'), false, 'Unsafe contact URL refused');

    // ---------- 3. Test Mode Billing, Configured Prices, Portal Routing & Failure Recovery ----------
    mock.mutate((st, ctl) => {
      st.tenant.billing = {
        ...st.tenant.billing,
        mode: 'test',
        customer: false,
        contact_url: 'https://harksome.example.invalid/contact',
        plans: {
          starter: { price_label: 'Configured Starter Rate', interval: 'month' },
          agency: { price_label: 'Configured Agency Rate', interval: 'month' }
        }
      };
      ctl.setCheckoutResponse(() => ({ ok: true, data: { url: 'javascript:alert(1)' } }));
    });
    await browser.click('[data-ct-action="refreshBilling"]');
    await browser.waitFor('!!document.querySelector("[data-ct-billing-mode=test]")', 'Test billing mode rendered');
    const testText = await browser.evaluate('document.getElementById("ctPanel").innerText');
    assert.ok(testText.includes('Configured Starter Rate') && testText.includes('Configured Agency Rate'), 'Configured pricing labels displayed');
    assert.ok(testText.includes('Test billing only'), 'Test mode warning displayed');

    // Unsafe checkout URL rejected gracefully
    await browser.click('[data-ct-action="checkout"][data-ct-plan="starter"]');
    await browser.waitFor('!!document.querySelector("[data-ct-billing-error=checkout]")', 'Unsafe checkout URL rejected cleanly');

    // Valid checkout URL returned in test mode
    mock.mutate((_st, ctl) => {
      ctl.setCheckoutResponse(() => ({ ok: true, data: { url: 'https://checkout.stripe.com/c/pay/cs_test_fictional_abc' } }));
    });
    await browser.click('[data-ct-action="checkout"][data-ct-plan="starter"]');
    await browser.waitFor('!!document.querySelector(".ct-urlbox a[href=\\"https://checkout.stripe.com/c/pay/cs_test_fictional_abc\\"]")', 'Safe test checkout link shown');

    // Simulate checkout error when org already has subscription -> recovery suggests portal
    mock.mutate((st, ctl) => {
      st.tenant.billing.customer = true;
      ctl.setCheckoutResponse(() => ({
        ok: false,
        status: 400,
        error: 'Organization already has a subscription; use the billing portal to manage plans'
      }));
    });
    await browser.click('[data-ct-action="refreshBilling"]');
    await browser.waitFor('!document.querySelector("[data-ct-action=portal]")?.disabled', 'Portal button enabled once customer exists');
    await browser.click('[data-ct-action="checkout"][data-ct-plan="agency"]');
    await browser.waitFor('document.querySelector("[data-ct-billing-error=checkout]")?.innerText.includes("Open billing portal")', 'Error recovery box offers billing portal CTA');

    // ---------- 4. Live Mode ONLY When Backend Explicitly Reports mode='live' + Active Subscription ----------
    const renewAt = new Date(Date.now() + 25 * 86400 * 1000).toISOString();
    mock.mutate(st => {
      st.tenant.organization.plan = 'starter';
      st.tenant.organization.status = 'active';
      st.tenant.billing = {
        mode: 'live',
        customer: true,
        plan: 'starter',
        status: 'active',
        trial_ends_at: null,
        subscription_status: 'active',
        cancel_at_period_end: true,
        current_period_end: renewAt
      };
    });
    await browser.click('[data-ct-action="refreshBilling"]');
    await browser.waitFor('!!document.querySelector("[data-ct-billing-mode=live]")', 'Live billing badge shown ONLY when backend reports live');
    const liveText = await browser.evaluate('document.getElementById("ctPanel").innerText');
    assert.ok(liveText.includes('Stripe live billing'), 'Live badge label shown');
    assert.equal(liveText.includes('Test billing only'), false, 'No test-only copy in live mode');
    assert.ok(liveText.includes('Cancellation scheduled'), 'Cancel-at-period-end warning displayed');
    // Active subscription routes plan buttons to billing portal instead of duplicate checkout
    assert.equal(await browser.evaluate('document.querySelectorAll("[data-ct-action=checkout]").length'), 0, 'Active subscription avoids duplicate checkout buttons');
    await browser.click('[data-ct-plan-card="agency"] [data-ct-action="portal"]');
    await browser.waitFor('!!document.querySelector(".ct-urlbox a[href=\\"https://billing.stripe.com/p/session/test_fictional_456\\"]")', 'Live portal link shown');

    // ---------- 5. Past-Due Payment Failure & Trial Expiry / Limit Handling ----------
    mock.mutate(st => {
      st.tenant.organization.status = 'past_due';
      st.tenant.billing.status = 'past_due';
      st.tenant.billing.subscription_status = 'past_due';
      st.tenant.usage = { workspaces: 1, seats: 5, contacts: 10000, emails: 42, api_calls: 180 };
      st.tenant.limits = { workspaces: 1, seats: 5, contacts: 10000 };
    });
    await browser.click('[data-ct-action="refreshBilling"]');
    await browser.waitFor('document.getElementById("ctPanel").innerText.includes("Payment attention required")', 'Past-due failure banner shown');
    const pastDueText = await browser.evaluate('document.getElementById("ctPanel").innerText');
    assert.ok(pastDueText.includes('Plan limit reached') && pastDueText.includes('Seats (5/5)'), 'Usage limit reached alert shown');

    // ---------- 6. Agency Guided Path, Member Invites & Two-Party Client Handoffs ----------
    mock.mutate((st, ctl) => {
      st.tenant.active = true;
      st.tenant.organization = {
        id: st.tenant.organization.id,
        name: 'Vanguard Agency',
        kind: 'agency',
        plan: 'trial',
        status: 'trialing',
        trial_ends_at: new Date(Date.now() + 2 * 86400 * 1000).toISOString(),
        owner: true
      };
      st.tenant.workspaces[0].kind = 'agency';
      st.tenant.workspaces[0].organization = 'Vanguard Agency';
      st.tenant.usage = { workspaces: 1, seats: 1, contacts: 3, emails: 0, api_calls: 0 };
      st.tenant.limits = { workspaces: 3, seats: 10, contacts: 1000 };
      st.tenant.billing = {
        mode: 'unconfigured',
        customer: false,
        plan: 'trial',
        status: 'trialing',
        trial_ends_at: st.tenant.organization.trial_ends_at,
        subscription_status: null,
        cancel_at_period_end: false,
        current_period_end: null
      };
      ctl.setTransfers([]);
    });
    await browser.click('[data-ct-action="refreshBilling"]');
    await browser.waitFor('document.getElementById("ctPanel").innerText.includes("Trial ends in")', 'Trial ending soon alert rendered');

    // Check Agency 4-step setup & inline client workspace creation
    await browser.click('#ctTab-setup');
    await browser.waitFor('!!document.querySelector("[data-ct-step=agency_workspace]")', 'Agency client workspace step rendered');
    await browser.type('#ctSetupWsName', 'Juniper Client');
    await browser.click('[data-ct-form="setupCreateWorkspace"] button[type="submit"]');
    await browser.waitFor('document.getElementById("ctPanel").innerText.includes("Juniper Client")', 'Client workspace created from Agency guide');

    // Verify Overview backward-compatible createWorkspace + first switchWs points to newly created workspace
    await browser.click('#ctTab-overview');
    await browser.click('[data-ct-action="toggleCreateWs"]');
    await browser.type('#ctCreateWsName', 'Northwind Advisory');
    await browser.click('[data-ct-form="createWorkspace"] button[type="submit"]');
    await browser.waitFor('document.getElementById("ctOverlay").innerText.includes("Northwind Advisory")', 'Overview created Northwind Advisory');
    const firstSwitchInfo = await browser.evaluate(`(() => {
      const btn = document.querySelector('#ctOverlay [data-ct-action="switchWs"]');
      return btn ? { text: btn.textContent.trim(), id: btn.dataset.ctId } : null;
    })()`);
    const northwindWs = mock.state.tenant.workspaces.find(w => w.name === 'Northwind Advisory');
    assert.ok(northwindWs, 'Northwind Advisory recorded in workspaces');
    assert.equal(firstSwitchInfo?.id, northwindWs.id, 'First [data-ct-action="switchWs"] targets the newly created workspace');

    // Improved member invites + role compare + role update + two-step revoke + re-invite
    await browser.click('#ctTab-access');
    await browser.waitFor('!!document.getElementById("ctInviteEmail")', 'Team & Access loaded');
    await browser.click('[data-ct-action="toggleRoleCompare"]');
    await browser.waitFor('!!document.querySelector(".ct-role-matrix")', 'Role comparison matrix shown');
    await browser.type('#ctInviteEmail', 'alex@juniper.invalid');
    await browser.type('#ctInviteName', 'Alex Rivera');
    await browser.type('#ctInviteRole', 'operator');
    await browser.click('[data-ct-form="inviteMember"] button[type="submit"]');
    await browser.waitFor('document.querySelector("[data-ct-member=\\"alex@juniper.invalid\\"]")', 'Invited member rendered');
    assert.equal(mock.recorded.tenants.at(-1).name, 'Alex Rivera', 'Optional display name passed to invite');

    // Promote Alex to Admin via inline role dropdown
    await browser.type('[data-ct-role-change="alex@juniper.invalid"]', 'admin');
    await browser.waitFor('document.querySelector("[data-ct-action=pickTransferCandidate][data-ct-email=\\"alex@juniper.invalid\\"]")', 'Promoted Admin appears as eligible handoff candidate');

    // Two-step revoke & re-invite
    await browser.click('[data-ct-action="startRevokeMember"][data-ct-email="alex@juniper.invalid"]');
    await browser.waitFor('!!document.querySelector(".ct-confirm-strip [data-ct-action=revokeMember]")', 'Two-step revoke confirmation shown');
    await browser.click('.ct-confirm-strip [data-ct-action="revokeMember"]');
    await browser.waitFor('!!document.querySelector("[data-ct-action=reinviteMember][data-ct-email=\\"alex@juniper.invalid\\"]")', 'Revoked member shows Re-invite button');
    await browser.click('[data-ct-action="reinviteMember"][data-ct-email="alex@juniper.invalid"]');
    await browser.waitFor('!!document.querySelector("[data-ct-action=pickTransferCandidate][data-ct-email=\\"alex@juniper.invalid\\"]")', 'Re-invited Admin restored');

    // Agency two-party handoff initiation
    await browser.click('[data-ct-action="pickTransferCandidate"][data-ct-email="alex@juniper.invalid"]');
    await browser.click('[data-ct-form="startTransfer"] button[type="submit"]');
    await browser.waitFor('document.getElementById("ctTransfersSection").innerText.includes("Handoff offer pending for alex@juniper.invalid")', 'Pending handoff receipt shown');

    // Non-owner Admin view: cannot invite Admin, CAN review & accept incoming transfer with two-step confirm
    const transferId = uid();
    mock.mutate((st, ctl) => {
      st.tenant.role = 'admin';
      st.tenant.email = 'alex@juniper.invalid';
      st.tenant.organization.owner = false;
      ctl.setTransfers([{ id: transferId, workspace: 'Juniper Client', email: 'alex@juniper.invalid' }]);
    });
    await browser.click('[data-ct-action="close"]');
    await browser.click('[data-do="refreshNow"]');
    await sleep(150);
    await browser.evaluate('window.cometTenants.open("access")');
    await browser.waitFor('!!document.querySelector("[data-ct-action=startAcceptTransfer]")', 'Incoming transfer displayed for recipient admin');
    assert.equal(await browser.evaluate('!!document.querySelector("#ctInviteRole option[value=admin]")'), false, 'Non-owner Admin cannot invite Admin role');
    await browser.click('[data-ct-action="startAcceptTransfer"]');
    await browser.waitFor('document.querySelector(".ct-confirm-strip.is-handoff")?.innerText.includes("14-day direct trial")', 'Recipient handoff confirmation explains 14-day trial & access reset');
    await browser.click('[data-ct-action="acceptTransfer"]');
    {
      const deadline = Date.now() + 5000;
      while (Date.now() < deadline && !mock.recorded.tenants.some(r => r.action === 'accept_transfer' && r.id === transferId)) {
        await sleep(30);
      }
    }
    assert.ok(mock.recorded.tenants.some(r => r.action === 'accept_transfer' && r.id === transferId), 'accept_transfer called with exact transfer ID');
    await sleep(150);

    // ---------- 7. Checkout Return URL Handling (?billing=checkout_return) ----------
    mock.mutate(st => {
      st.tenant.role = 'owner';
      st.tenant.email = 'founder@solstice.invalid';
      st.tenant.organization.owner = true;
      st.tenant.organization.status = 'trialing';
      st.tenant.billing.mode = 'test';
      st.tenant.billing.status = 'trialing';
    });
    await browser.goto(origin + '/?billing=checkout_return#' + TOKEN);
    await browser.waitFor('!!document.querySelector("[data-ct-billing-return=checkout_return]")', 'Checkout return banner auto-opened on billing tab');
    assert.equal(await browser.evaluate('new URLSearchParams(location.search).has("billing")'), false, 'Query param cleaned cleanly via replaceState');
    const retText = await browser.evaluate('document.querySelector("[data-ct-billing-return=checkout_return]").innerText');
    assert.ok(retText.includes('webhook') && retText.includes('never activates billing on its own'), 'Checkout return clarifies webhook authority');

    // Trigger checkout_cancel via exposed integrator hook
    await browser.evaluate('window.cometTenants.handleBillingReturn("checkout_cancel")');
    await browser.waitFor('!!document.querySelector("[data-ct-billing-return=checkout_cancel]")', 'checkout_cancel hook handled');

    // ---------- 8. Expired Trial Safety Controls (Revoke Kept Open!) & Mandates Hooks ----------
    mock.mutate(st => {
      st.tenant.active = false;
      st.tenant.organization.trial_ends_at = new Date(Date.now() - 86400 * 1000).toISOString();
      st.tenant.billing.trial_ends_at = st.tenant.organization.trial_ends_at;
    });
    await browser.click('[data-ct-action="refreshBilling"]');
    await browser.waitFor('document.getElementById("ctPanel").innerText.includes("Trial period ended")', 'Expired trial banner shown');
    await browser.click('#ctTab-access');
    assert.equal(await browser.evaluate('document.querySelector("[data-ct-form=inviteMember] button[type=submit]").disabled'), true, 'Invites disabled when trial expired');
    assert.equal(await browser.evaluate('document.querySelector("[data-ct-action=startRevokeMember]")?.disabled'), false, 'Revoke stays enabled as a safety control when trial expired');
    await browser.click('[data-ct-action="close"]');

    // Scoped Mandates: 0-agent guided state
    await browser.evaluate(`window.CometMandates.open({
      agents: [],
      workspaceId: '11111111-1111-4111-8111-111111111111',
      workspaceName: 'Solstice Direct',
      call: async p => ({ operations: ['console_snapshot'], grants: [] })
    })`);
    await browser.waitFor('!!document.querySelector(".cm-guide-card")', 'Zero-agent guided card shown in mandates');
    assert.equal((await browser.evaluate('window.CometMandates.getState()')).agentCount, 0, 'getState reports 0 agents');
    await browser.click('[data-cm-action="close"]');

    // Scoped Mandates: risk filter pills (zero prechecks), MCP reference, and inactive subscription lock keeping revoke open
    const agentId = mock.state.agents[0].id;
    mock.mutate((_st, ctl) => {
      ctl.setMandateGrants([{
        agent_id: agentId,
        operations: ['console_snapshot'],
        expires_at: new Date(Date.now() + 86400 * 1000).toISOString(),
        granted_by: 'founder@solstice.invalid'
      }]);
    });
    await browser.evaluate(`window.CometMandates.open({
      agents: ${JSON.stringify(mock.state.agents)},
      workspaceId: '11111111-1111-4111-8111-111111111111',
      workspaceName: 'Solstice Direct',
      subscriptionActive: false,
      call: async payload => {
        const r = await fetch('/api/mandates', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ${TOKEN}' },
          body: JSON.stringify(payload)
        });
        return r.json();
      }
    })`);
    await browser.waitFor('!!document.querySelector("[data-cm-risk-filter=high]")', 'Risk filter pills rendered');
    await browser.waitFor('!!document.querySelector("details.cm-details")', 'MCP connection reference rendered');
    assert.equal(await browser.evaluate('document.querySelector("[data-cm-action=submit-grant]").disabled'), true, 'New grants disabled when subscriptionActive is false');
    assert.equal(await browser.evaluate('document.querySelector("[data-cm-action=start-revoke]").disabled'), false, 'Revoke grant remains enabled when subscription inactive');

    await browser.click('[data-cm-risk-filter="high"]');
    assert.ok(await browser.evaluate('document.querySelectorAll("[data-cm-op]").length >= 1'), 'High risk filter shows high-risk operations');
    await browser.click('[data-cm-risk-filter="all"]');

    // Revoke active grant even while subscription is inactive
    await browser.click('[data-cm-action="start-revoke"]');
    await browser.click('[data-cm-action="confirm-revoke"]');
    await browser.waitFor('!document.querySelector("[data-cm-action=start-revoke]")', 'Active grant revoked while subscription inactive');
    assert.equal(await browser.evaluate('document.querySelectorAll("[data-cm-op]:checked").length'), 0, 'Zero checkboxes prechecked after revoke');
    await browser.click('[data-cm-action="close"]');

    // ---------- 9. Accessible Mobile Layout Verification (390x844) ----------
    await browser.setViewport(390, 844, true);
    mock.mutate(st => {
      st.tenant.active = true;
      st.tenant.organization.trial_ends_at = new Date(Date.now() + 10 * 86400 * 1000).toISOString();
      st.tenant.billing.trial_ends_at = st.tenant.organization.trial_ends_at;
    });
    await browser.click('[data-do="refreshNow"]');
    await sleep(150);
    await browser.click('#ctMobileTrigger');
    await browser.waitFor('document.getElementById("ctOverlay")?.offsetWidth > 0', 'Mobile overlay open');
    for (const tabId of ['overview', 'setup', 'inbox', 'access', 'billing']) {
      await browser.click('#ctTab-' + tabId);
      const overflow = await browser.evaluate('document.documentElement.scrollWidth > innerWidth');
      assert.equal(overflow, false, `Zero horizontal overflow on mobile tab ${tabId}`);
    }
    await browser.click('[data-ct-action="close"]');

    // Mobile zero-overflow check in CometMandates too
    await browser.evaluate(`window.CometMandates.open({
      agents: ${JSON.stringify(mock.state.agents)},
      workspaceId: '11111111-1111-4111-8111-111111111111',
      workspaceName: 'Solstice Direct',
      call: async payload => {
        const r = await fetch('/api/mandates', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ${TOKEN}' },
          body: JSON.stringify(payload)
        });
        return r.json();
      }
    })`);
    await browser.waitFor('!!document.querySelector("[data-cm-agent-id]")', 'Mobile mandates agent list visible');
    assert.equal(await browser.evaluate('document.documentElement.scrollWidth > innerWidth'), false, 'Zero horizontal overflow on mobile mandates rail');
    await browser.click('[data-cm-agent-id]');
    await browser.waitFor('!!document.querySelector("details.cm-details")', 'Mobile mandates detail pane visible');
    assert.equal(await browser.evaluate('document.documentElement.scrollWidth > innerWidth'), false, 'Zero horizontal overflow on mobile mandates detail');
    await browser.click('[data-cm-action="close"]');

    assert.equal(browser.errors.length, 0, `Unexpected browser errors:\n${browser.errors.join('\n')}`);
    console.log('ALL SAAS ONBOARDING & BILLING E2E CHECKS PASSED');
  } finally {
    await browser.close();
    await new Promise(ok => server.close(ok));
  }
}

run().catch(err => {
  console.error(err);
  process.exit(1);
});
