#!/usr/bin/env node
/**
 * Real headless Chrome E2E verification for owner UI bindings & authenticated Unipile callbacks:
 * 1. Delivery issues in Inbox & Campaigns with owner-authorized resolution confirmation
 *    (delivery_resolve retry/not_delivered + daily_limit sender controls).
 * 2. Unipile account management in Settings with per-workspace allowlist, dedicated env alias,
 *    and real authenticated POST /webhooks/unipile/hosted-auth callbacks against an ephemeral
 *    local 127.0.0.1 mock Unipile server (COMET_UNIPILE_SIMULATED_LOOPBACK=1):
 *    - non-allowlisted vs allowlisted alias readiness,
 *    - automatic callback completion with alias HMAC signature + Unipile-Auth + mailbox address
 *      identity verification (including 401 bad-auth, 409 identity-mismatch, 200 processed,
 *      and 200 duplicate idempotency),
 *    - Hosted Auth status refresh button (modal + card) with zero manual token/account ID entry,
 *    - sync outage error visibility/dismiss, CREDENTIALS -> Reconnect via callback, disconnect.
 * 3. Zero automatic provider HTTP activity on login/navigation/refresh/inspect,
 *    no raw credential entry, intact live_providers_disabled lock, and desktop + 390x844 mobile QA.
 */

import { execFileSync, spawn } from 'node:child_process';
import { createHmac } from 'node:crypto';
import { createServer } from 'node:http';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import assert from 'node:assert/strict';

const BASE_URL = process.env.COMET_URL;
const HUMAN = process.env.COMET_HUMAN;
const AGENT = process.env.COMET_AGENT;
const DATABASE_URL = process.env.DATABASE_URL || '';
const MOCK_PORT = Number(process.env.UNIPILE_MOCK_PORT || 0);
const MOCK_API_KEY = process.env.UNIPILE_UI_TEST_API_KEY || '';
const MOCK_ALIAS_WEBHOOK_SECRET = process.env.UNIPILE_UI_TEST_WEBHOOK_SECRET || '';
const HOSTED_AUTH_HEADER = process.env.COMET_UNIPILE_HOSTED_AUTH_AUTH || '';
const ALLOWED_ALIAS = process.env.UNIPILE_UI_TEST_ALIAS || 'env:UNIPILE_UI_TEST';
const CHROME_BIN = process.env.CHROME_BIN || 'google-chrome';
const SHOTS_DIR = process.env.COMET_SHOTS_DIR || '';

if (!BASE_URL || !HUMAN || !AGENT || !DATABASE_URL || !MOCK_PORT || !MOCK_API_KEY || !MOCK_ALIAS_WEBHOOK_SECRET) {
  console.error(
    'Set COMET_URL, COMET_HUMAN, COMET_AGENT, DATABASE_URL, UNIPILE_MOCK_PORT, UNIPILE_UI_TEST_API_KEY, UNIPILE_UI_TEST_WEBHOOK_SECRET'
  );
  process.exit(2);
}

const dbUrlObj = new URL(DATABASE_URL);
assert.ok(
  ['postgres:', 'postgresql:'].includes(dbUrlObj.protocol) &&
    ['', '127.0.0.1', 'localhost', '[::1]', '::1'].includes(dbUrlObj.hostname) &&
    dbUrlObj.searchParams.getAll('host').every(h => h.startsWith('/') || ['127.0.0.1', 'localhost', '::1'].includes(h)),
  `Refusing non-loopback DATABASE_URL host: ${dbUrlObj.hostname}`
);

function sqlExec(sql) {
  return execFileSync('psql', [DATABASE_URL, '-v', 'ON_ERROR_STOP=1', '-tAq', '-c', sql], {
    encoding: 'utf8'
  }).trim();
}

const uid = () => crypto.randomUUID();
const sleep = ms => new Promise(r => setTimeout(r, ms));
const EXPECTED_NOTIFY_URL = BASE_URL.replace(/\/$/, '') + '/webhooks/unipile/hosted-auth';
const SENDER_ADDRESS = 'founders-ui@example.invalid';

async function mcp(name, args = {}, token = AGENT) {
  const resp = await fetch(BASE_URL + '/mcp', {
    method: 'POST',
    headers: {
      Authorization: 'Bearer ' + token,
      'Content-Type': 'application/json',
      Accept: 'application/json, text/event-stream',
      'MCP-Protocol-Version': '2025-11-25'
    },
    body: JSON.stringify({ jsonrpc: '2.0', id: uid(), method: 'tools/call', params: { name, arguments: args } })
  });
  assert.equal(resp.status, 200, `MCP ${name} HTTP ${resp.status}`);
  const msg = await resp.json();
  assert.ok(!msg.error, `MCP ${name} JSON-RPC error: ${JSON.stringify(msg.error)}`);
  assert.ok(!msg.result.isError, `MCP ${name} tool error: ${JSON.stringify(msg.result)}`);
  return msg.result.structuredContent;
}

async function mcpMutate(name, args, token = AGENT) {
  return mcp(name, { ...args, request_id: uid() }, token);
}

async function ownerCmd(name, args, token = HUMAN) {
  const resp = await fetch(BASE_URL + '/api/command', {
    method: 'POST',
    headers: {
      Authorization: 'Bearer ' + token,
      'Content-Type': 'application/json',
      'Idempotency-Key': uid()
    },
    body: JSON.stringify({ name, arguments: args })
  });
  const body = await resp.json();
  assert.equal(resp.status, 200, `ownerCmd ${name} failed: ${JSON.stringify(body)}`);
  return body;
}

function signUnipileBody(secret, rawBody, timestampSec = Math.floor(Date.now() / 1000)) {
  const digest = createHmac('sha256', secret).update(`${timestampSec}.${rawBody}`).digest('hex');
  return `t=${timestampSec},v0=${digest}`;
}

async function postHostedAuthCallback(payload, {
  signatureSecret = MOCK_ALIAS_WEBHOOK_SECRET,
  authHeader = HOSTED_AUTH_HEADER,
  includeSignature = true,
  includeAuthHeader = Boolean(HOSTED_AUTH_HEADER),
  timestampSec = Math.floor(Date.now() / 1000)
} = {}) {
  const rawBody = JSON.stringify(payload);
  const headers = { 'Content-Type': 'application/json' };
  if (includeSignature) {
    headers['unipile-signature'] = signUnipileBody(signatureSecret, rawBody, timestampSec);
  }
  if (includeAuthHeader && authHeader) {
    headers['Unipile-Auth'] = authHeader;
  }
  const resp = await fetch(EXPECTED_NOTIFY_URL, {
    method: 'POST',
    headers,
    body: rawBody
  });
  const body = await resp.json();
  return { status: resp.status, body };
}

function startMockUnipile(port) {
  const state = {
    requests: [],
    hostedLinks: [],
    accountStatus: 'OK',
    failNextGet: false,
    accountId: 'acc_ui_email_1',
    mailIdentity: SENDER_ADDRESS
  };

  const server = createServer((req, res) => {
    const chunks = [];
    req.on('data', c => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      const body = raw ? JSON.parse(raw) : null;
      const url = new URL(req.url, `http://127.0.0.1:${port}`);
      state.requests.push({ method: req.method, path: url.pathname, query: url.search, body });

      if (req.headers['x-api-key'] !== MOCK_API_KEY) {
        res.writeHead(401, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ type: 'errors/unauthorized', title: 'Invalid API key' }));
        return;
      }

      if (req.method === 'POST' && url.pathname === '/api/v1/hosted/accounts/link') {
        const flow = body?.type || 'create';
        state.hostedLinks.push({
          flow,
          stateToken: body?.name || '',
          notifyUrl: body?.notify_url || null,
          reconnectAccount: body?.reconnect_account || null,
          providers: body?.providers || null
        });
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          object: 'HostedAuthUrl',
          url: `http://127.0.0.1:${port}/hosted-wizard/${flow}`
        }));
        return;
      }

      if (req.method === 'GET' && url.pathname === `/api/v1/accounts/${state.accountId}`) {
        if (state.failNextGet) {
          state.failNextGet = false;
          res.writeHead(500, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ type: 'errors/provider_unavailable', title: 'Simulated sync outage' }));
          return;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          id: state.accountId,
          type: 'GOOGLE_OAUTH',
          status: state.accountStatus,
          sources: [{ id: 'src_1', status: state.accountStatus }],
          connection_params: {
            mail: {
              username: state.mailIdentity,
              imap_host: 'imap.gmail.com'
            }
          }
        }));
        return;
      }

      if (req.method === 'DELETE' && url.pathname === `/api/v1/accounts/${state.accountId}`) {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ object: 'AccountDeleted' }));
        return;
      }

      res.writeHead(404, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ type: 'errors/not_found', title: 'Not found' }));
    });
  });

  return new Promise((resolve, reject) => {
    server.on('error', reject);
    server.listen(port, '127.0.0.1', () => resolve({ server, state }));
  });
}

class CDPBrowser {
  constructor(proc, ws, userDataDir) {
    this.proc = proc;
    this.ws = ws;
    this.userDataDir = userDataDir;
    this.seq = 0;
    this.pending = new Map();
    this.errors = [];
    ws.addEventListener('message', ev => {
      const msg = JSON.parse(String(ev.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else resolve(msg.result);
      } else if (msg.method === 'Runtime.exceptionThrown') {
        const desc = msg.params?.exceptionDetails?.exception?.description || msg.params?.exceptionDetails?.text || 'JS exception';
        this.errors.push(desc);
      } else if (msg.method === 'Log.entryAdded' && msg.params?.entry?.level === 'error') {
        this.errors.push('Console error: ' + msg.params.entry.text);
      }
    });
  }

  send(method, params = {}) {
    const id = ++this.seq;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expr) {
    const res = await this.send('Runtime.evaluate', {
      expression: `(async () => { return (${expr}); })()`,
      awaitPromise: true,
      returnByValue: true
    });
    if (res.exceptionDetails) {
      throw new Error(res.exceptionDetails.exception?.description || res.exceptionDetails.text);
    }
    return res.result?.value;
  }

  async waitFor(expr, label = expr, timeoutMs = 20000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const val = await this.eval(expr);
      if (val) return val;
      await sleep(80);
    }
    const bodyText = await this.eval('document.body.innerText.slice(0, 1000)');
    throw new Error(`Timed out waiting for ${label}. Page text:\n${bodyText}`);
  }

  async setViewport(width, height, mobile = false) {
    await this.send('Emulation.setDeviceMetricsOverride', {
      width, height, deviceScaleFactor: mobile ? 2 : 1, mobile
    });
    await sleep(80);
  }

  async goto(url) {
    await this.send('Page.navigate', { url });
    await this.waitFor('document.readyState === "complete"', 'document ready');
    await sleep(120);
  }

  async click(selector) {
    await this.waitFor(`!!document.querySelector(${JSON.stringify(selector)})`, `selector ${selector}`);
    const ok = await this.eval(`(() => {
      const el = document.querySelector(${JSON.stringify(selector)});
      if (!el || el.disabled) return false;
      el.scrollIntoView({ block: 'nearest' });
      el.click();
      return true;
    })()`);
    assert.ok(ok, `Could not click ${selector}`);
    await sleep(120);
  }

  async type(selector, value) {
    await this.waitFor(`!!document.querySelector(${JSON.stringify(selector)})`, `input ${selector}`);
    await this.eval(`(() => {
      const el = document.querySelector(${JSON.stringify(selector)});
      el.focus();
      el.value = ${JSON.stringify(value)};
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
    })()`);
    await sleep(60);
  }

  async screenshot(name) {
    if (!SHOTS_DIR) return;
    mkdirSync(SHOTS_DIR, { recursive: true });
    const { data } = await this.send('Page.captureScreenshot', { format: 'png' });
    writeFileSync(join(SHOTS_DIR, name), Buffer.from(data, 'base64'));
  }

  async holdNextRequest(urlPattern, timeoutMs = 10000) {
    let heldRequestId = null;
    let released = false;
    let paused = false;
    let resolvePaused = null;
    let holdTimer = null;
    let releasePromise = null;
    const pausedPromise = new Promise(resolve => { resolvePaused = resolve; });

    const onMessage = ev => {
      const msg = JSON.parse(String(ev.data));
      if (msg.method !== 'Fetch.requestPaused') return;
      const requestId = msg.params?.requestId;
      if (!requestId) return;
      if (released || heldRequestId) {
        this.send('Fetch.continueRequest', { requestId }).catch(() => {});
        return;
      }
      heldRequestId = requestId;
      paused = true;
      holdTimer = setTimeout(() => { release().catch(() => {}); }, timeoutMs);
      holdTimer.unref?.();
      resolvePaused(msg.params);
    };

    const release = () => {
      if (releasePromise) return releasePromise;
      released = true;
      clearTimeout(holdTimer);
      releasePromise = (async () => {
        const requestId = heldRequestId;
        heldRequestId = null;
        if (requestId) {
          await this.send('Fetch.continueRequest', { requestId }).catch(() => {});
        }
        await this.send('Fetch.disable').catch(() => {});
        this.ws.removeEventListener('message', onMessage);
      })();
      return releasePromise;
    };

    this.ws.addEventListener('message', onMessage);
    try {
      await this.send('Fetch.enable', {
        patterns: [{ urlPattern, requestStage: 'Request' }]
      });
    } catch (err) {
      this.ws.removeEventListener('message', onMessage);
      throw err;
    }

    return {
      waitUntilPaused: async () => {
        if (paused) return;
        let waitTimer;
        try {
          await Promise.race([
            pausedPromise,
            new Promise((_, reject) => {
              waitTimer = setTimeout(() => reject(new Error(`Timed out waiting for paused request matching ${urlPattern}`)), timeoutMs);
            })
          ]);
        } finally {
          clearTimeout(waitTimer);
        }
      },
      release
    };
  }

  async close() {
    try { this.ws.close(); } catch {}
    try { this.proc.kill('SIGTERM'); } catch {}
    await sleep(150);
    try { rmSync(this.userDataDir, { recursive: true, force: true }); } catch {}
  }
}

async function launchChrome() {
  const port = 19422 + Math.floor(Math.random() * 1000);
  const userDataDir = mkdtempSync(join(tmpdir(), 'comet-chrome-671-'));
  const proc = spawn(CHROME_BIN, [
    '--headless=new',
    '--no-sandbox',
    '--disable-gpu',
    '--disable-dev-shm-usage',
    '--window-size=1280,860',
    `--remote-debugging-port=${port}`,
    `--user-data-dir=${userDataDir}`,
    'about:blank'
  ], { stdio: 'ignore' });

  let wsUrl = null;
  for (let i = 0; i < 60; i++) {
    try {
      const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
      const p = targets.find(t => t.type === 'page' && t.webSocketDebuggerUrl);
      if (p) { wsUrl = p.webSocketDebuggerUrl; break; }
    } catch {}
    await sleep(100);
  }
  assert.ok(wsUrl, 'Failed to connect to headless Chrome DevTools');
  const ws = new WebSocket(wsUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  const browser = new CDPBrowser(proc, ws, userDataDir);
  await browser.send('Page.enable');
  await browser.send('Runtime.enable');
  await browser.send('Log.enable');
  return browser;
}

async function waitForIssue(planId, timeoutMs = 25000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const res = await mcp('delivery_issues', { plan_id: planId });
    if (res.issues?.length) return res.issues[0];
    await sleep(300);
  }
  throw new Error(`Timed out waiting for delivery issue on plan ${planId}`);
}

async function run() {
  const mock = await startMockUnipile(MOCK_PORT);
  const browser = await launchChrome();

  try {
    // Seed a simulation sender + two approved due plans:
    // (1) +sim-refuse-once -> fails once, then owner Retry succeeds!
    // (2) +sim-refuse -> fails permanently, then owner Skip resolves it!
    const me = await mcp('identity');
    await ownerCmd('agent_set', {
      id: me.id, enabled: true, can_write: true, can_publish: false, send_mode: 'review'
    });
    const simSender = await ownerCmd('sender_save', {
      name: 'Simulation Desk', channel: 'email', address: 'desk-' + uid().slice(0, 6) + '@example.invalid', daily_limit: 50
    });
    const simSenderB = await ownerCmd('sender_save', {
      name: 'Simulation Desk B', channel: 'email', address: 'desk-b-' + uid().slice(0, 6) + '@example.invalid', daily_limit: 50
    });
    const retryContact = await mcpMutate('contact_create', {
      name: 'Morgan Retry', email: uid().slice(0, 8) + '+sim-refuse-once@example.invalid', company: 'Retry Labs'
    });
    const skipContact = await mcpMutate('contact_create', {
      name: 'Taylor Skip', email: uid().slice(0, 8) + '+sim-refuse@example.invalid', company: 'Skip Works'
    });
    const aud = await mcpMutate('audience_save', {
      name: 'Delivery Recovery Cohort', contact_ids: [retryContact.id, skipContact.id]
    });
    const camp = await mcpMutate('campaign_save', {
      name: 'Delivery Recovery Campaign', audience_id: aud.id, status: 'active'
    });
    const nowIso = new Date(Date.now() - 5000).toISOString();
    const laterIso = '2031-03-08T14:00:00Z';

    const retryPlan = await mcpMutate('plan_save', {
      campaign_id: camp.id, contact_id: retryContact.id, contact_version: retryContact.version,
      touches: [
        { channel: 'email', sender_id: simSender.id, subject: 'Retryable check-in', body: 'Hello Morgan.', due_at: nowIso },
        { channel: 'email', sender_id: simSender.id, subject: 'Follow-up note', body: 'Checking in again.', due_at: laterIso }
      ]
    });
    await ownerCmd('plan_decide', { id: retryPlan.id, version: 1, approve: true });

    const skipPlan = await mcpMutate('plan_save', {
      campaign_id: camp.id, contact_id: skipContact.id, contact_version: skipContact.version,
      touches: [
        { channel: 'email', sender_id: simSenderB.id, subject: 'Refused intro', body: 'Hello Taylor.', due_at: nowIso },
        { channel: 'email', sender_id: simSenderB.id, subject: 'Later follow-up', body: 'Still here.', due_at: laterIso }
      ]
    });
    await ownerCmd('plan_decide', { id: skipPlan.id, version: 1, approve: true });

    // Wait for the background worker to record both simulated failures.
    const retryIssue = await waitForIssue(retryPlan.id);
    const skipIssue = await waitForIssue(skipPlan.id);
    assert.equal(retryIssue.state, 'failed');
    assert.equal(skipIssue.state, 'failed');
    assert.equal(retryIssue.later_touches, 1);

    // Seed a 4-state non-delivered plan (simulated_accepted, dispatching, unknown, failed)
    // plus a second unknown delivery for Check again vs It arrived UI verification.
    const statesContact = await mcpMutate('contact_create', {
      name: 'Jordan States', email: uid().slice(0, 8) + '@example.invalid', company: 'State Audit Co'
    });
    const checkContact = await mcpMutate('contact_create', {
      name: 'Devon Unknown', email: uid().slice(0, 8) + '@example.invalid', company: 'Check Labs'
    });
    const statesAud = await mcpMutate('audience_save', {
      name: 'Worker States Cohort', contact_ids: [statesContact.id, checkContact.id]
    });
    const statesCamp = await mcpMutate('campaign_save', {
      name: 'Worker States Campaign', audience_id: statesAud.id, status: 'active'
    });
    const statesPlan = await mcpMutate('plan_save', {
      campaign_id: statesCamp.id, contact_id: statesContact.id, contact_version: statesContact.version,
      touches: [
        { channel: 'email', sender_id: simSender.id, subject: 'Accepted touch', body: 'Accepted body.', due_at: '2031-04-01T10:00:00Z' },
        { channel: 'email', sender_id: simSender.id, subject: 'Dispatching touch', body: 'Dispatching body.', due_at: '2031-04-02T10:00:00Z' },
        { channel: 'email', sender_id: simSender.id, subject: 'Unknown touch', body: 'Unknown body.', due_at: '2031-04-03T10:00:00Z' },
        { channel: 'email', sender_id: simSender.id, subject: 'Failed touch', body: 'Failed body.', due_at: '2031-04-04T10:00:00Z' }
      ]
    });
    await ownerCmd('plan_decide', { id: statesPlan.id, version: 1, approve: true });

    const checkPlan = await mcpMutate('plan_save', {
      campaign_id: statesCamp.id, contact_id: checkContact.id, contact_version: checkContact.version,
      touches: [
        { channel: 'email', sender_id: simSenderB.id, subject: 'Unknown check touch', body: 'Checking unknown.', due_at: '2031-04-05T10:00:00Z' }
      ]
    });
    await ownerCmd('plan_decide', { id: checkPlan.id, version: 1, approve: true });

    // Helper to insert worker action + delivery_job rows in our disposable local test DB.
    function seedWorkerRow(planRow, touchIdx, contactRow, senderRow, status, reason, resend) {
      const t = planRow.touches[touchIdx];
      const reasonSql = reason ? `'${reason.replace(/'/g, "''")}'` : 'NULL';
      const aid = sqlExec(`
        INSERT INTO actions(workspace_id,actor_id,contact_id,contact_version,recipient,subject,body,status,channel,sender_id,plan_id,plan_version,touch_id,decided_at)
        VALUES('${me.workspace_id}','${me.id}','${contactRow.id}',1,'${contactRow.email}','${t.subject}','${t.body}','${status}','email','${senderRow.id}','${planRow.id}',1,'${t.id}',now())
        RETURNING id
      `);
      sqlExec(`
        INSERT INTO delivery_jobs(workspace_id,action_id,provider,attempts,last_attempt_at,resend,reason)
        VALUES('${me.workspace_id}','${aid}','simulation',1,now(),${resend ? 'true' : 'false'},${reasonSql})
      `);
      return { touchId: t.id, deliveryId: aid };
    }

    const accRow = seedWorkerRow(statesPlan, 0, statesContact, simSender, 'simulated_accepted', null, true);
    const dispRow = seedWorkerRow(statesPlan, 1, statesContact, simSender, 'dispatching', null, true);
    const unkArriveRow = seedWorkerRow(statesPlan, 2, statesContact, simSender, 'unknown', 'no answer from provider', false);
    const failRow = seedWorkerRow(statesPlan, 3, statesContact, simSender, 'failed', 'simulated refusal', false);
    const unkCheckRow = seedWorkerRow(checkPlan, 0, checkContact, simSenderB, 'unknown', 'provider timeout on receipt', false);

    // 1. Sign into console in headless Chrome.
    await browser.setViewport(1280, 860, false);
    await browser.goto(BASE_URL + '/');
    await browser.type('#token', HUMAN);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('!document.getElementById("shell").hidden && document.querySelector(".card.open")', 'Inbox with delivery issues');

    // Verify ZERO provider HTTP calls happened during login or Inbox inspection.
    assert.equal(mock.state.requests.length, 0, 'Zero provider calls on login/Inbox');

    // 2. Verify Delivery Issues UI in Inbox & Campaigns worker state fidelity!
    const inboxText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(inboxText.includes('Delivery failed') || inboxText.includes('Unknown outcome'), 'Inbox shows delivery issue badge');
    assert.ok(inboxText.includes('Owner authorization'), 'Inbox explains owner authorization');
    await browser.screenshot('owner-delivery-issue-inbox.png');

    // Verify Campaigns screen: failed, unknown, simulated_accepted, and dispatching MUST NEVER
    // be counted as delivered or shown green (.chip.good)!
    await browser.click('[data-do="nav:Campaigns"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Worker States Campaign")', 'Campaigns lists Worker States Campaign');
    await browser.click(`[data-do="selectCampaign:${statesCamp.id}"]`);
    await browser.waitFor(`!!document.querySelector('[data-plan-id="${statesPlan.id}"]')`, 'Worker States plan card rendered');

    const statesCardInfo = await browser.eval(`(() => {
      const card = document.querySelector('[data-plan-id="${statesPlan.id}"]');
      const det = card.querySelector('details');
      if (det) det.open = true;
      const touches = [...card.querySelectorAll('.touch')].map(el => ({
        id: el.dataset.touchId,
        status: el.dataset.deliveryStatus,
        goodChips: el.querySelectorAll('.chip.good').length,
        text: el.innerText
      }));
      return { text: card.innerText, touches };
    })()`);
    assert.ok(statesCardInfo.text.includes('0/4 delivered'), `Expected 0/4 delivered, got:\n${statesCardInfo.text}`);
    assert.ok(statesCardInfo.text.includes('3 unconfirmed'), 'Expected 3 unconfirmed (accepted+dispatching+unknown)');
    assert.ok(statesCardInfo.text.includes('1 failed'), 'Expected 1 failed');
    for (const t of statesCardInfo.touches) {
      assert.equal(t.goodChips, 0, `Touch ${t.status} must NOT have green .chip.good badge`);
    }
    const unkTouchDom = statesCardInfo.touches.find(t => t.id === unkArriveRow.touchId);
    assert.ok(unkTouchDom.text.includes('Unknown outcome') && unkTouchDom.text.includes('No answer from provider'), 'Unknown touch displays status & reason');
    assert.ok(unkTouchDom.text.includes('Check again') && unkTouchDom.text.includes('It arrived') && unkTouchDom.text.includes('Skip') && unkTouchDom.text.includes('Retry'), 'Unknown touch displays authorized check/resolve controls');
    const accTouchDom = statesCardInfo.touches.find(t => t.id === accRow.touchId);
    assert.ok(accTouchDom.text.includes('Accepted (unconfirmed)') && accTouchDom.text.includes('Check status'), 'Accepted touch displays unconfirmed chip & Check status');
    const dispTouchDom = statesCardInfo.touches.find(t => t.id === dispRow.touchId);
    assert.ok(dispTouchDom.text.includes('Dispatching'), 'Dispatching touch displays Dispatching chip');
    const failTouchDom = statesCardInfo.touches.find(t => t.id === failRow.touchId);
    assert.ok(failTouchDom.text.includes('Failed') && failTouchDom.text.includes('Simulated refusal'), 'Failed touch displays Failed chip & failure reason');

    // Return to Delivery Recovery Campaign to verify exception drill-down too.
    await browser.click(`[data-do="selectCampaign:${camp.id}"]`);
    await browser.waitFor('document.getElementById("main").innerText.includes("failed delivery")', 'Campaign exceptions show failed delivery');
    await browser.click('[data-do^="openInboxItem:issue:"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox" && document.querySelector(".card.open")', 'Resolve in Inbox drill-down');

    // 2a. Unknown outcome #1: Check again (delivery_check, non-sending) -> switches to checking state!
    const unkCheckExp = await browser.eval(`document.querySelector('[data-do="toggleCard:issue:${unkCheckRow.touchId}"]')?.getAttribute('aria-expanded')`);
    if (unkCheckExp !== 'true') await browser.click(`[data-do="toggleCard:issue:${unkCheckRow.touchId}"]`);
    await browser.waitFor(`!!document.querySelector('[data-do="deliveryCheck:${unkCheckRow.deliveryId}"]')`, 'Unknown issue Check again button');
    await browser.click(`[data-do="deliveryCheck:${unkCheckRow.deliveryId}"]`);
    await browser.waitFor(`document.getElementById("main").innerText.includes("Asking the provider now")`, 'Unknown issue transitioned to checking state');

    // 2b. Unknown outcome #2: It arrived -> owner confirmation modal -> Confirm arrived -> becomes delivered (simulated)!
    const unkArrExp = await browser.eval(`document.querySelector('[data-do="toggleCard:issue:${unkArriveRow.touchId}"]')?.getAttribute('aria-expanded')`);
    if (unkArrExp !== 'true') await browser.click(`[data-do="toggleCard:issue:${unkArriveRow.touchId}"]`);
    await browser.click(`[data-do="openDeliveryResolve:${unkArriveRow.deliveryId}:delivered"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Confirm message arrived?")', 'Unknown delivered confirmation modal');
    await browser.click(`[data-do="confirmDeliveryResolve:${unkArriveRow.deliveryId}:delivered"]`);
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="toggleCard:issue:${unkArriveRow.touchId}"]')`, 'Confirmed unknown issue cleared from Inbox');

    // Verify in Campaigns that ONLY the confirmed simulated touch is now counted delivered (1/4) and green!
    await browser.click('[data-do="nav:Campaigns"]');
    await browser.click(`[data-do="selectCampaign:${statesCamp.id}"]`);
    await browser.waitFor(`document.querySelector('[data-plan-id="${statesPlan.id}"]')?.innerText.includes("1/4 delivered")`, 'Confirmed touch increments delivered to 1/4');
    const afterConfirmTouches = await browser.eval(`(() => {
      const card = document.querySelector('[data-plan-id="${statesPlan.id}"]');
      const det = card.querySelector('details');
      if (det) det.open = true;
      return [...card.querySelectorAll('.touch')].map(el => ({
        id: el.dataset.touchId,
        status: el.dataset.deliveryStatus,
        goodChips: el.querySelectorAll('.chip.good').length
      }));
    })()`);
    assert.equal(afterConfirmTouches.find(t => t.id === unkArriveRow.touchId).goodChips, 1, 'Confirmed simulated touch has green .chip.good');
    for (const nonDelId of [accRow.touchId, dispRow.touchId, failRow.touchId]) {
      assert.equal(afterConfirmTouches.find(t => t.id === nonDelId).goodChips, 0, `Non-delivered touch ${nonDelId} still has 0 green chips`);
    }
    const mcpStatesPlan = (await mcp('plan_list', { campaign_id: statesCamp.id })).plans.find(p => p.id === statesPlan.id);
    assert.equal(mcpStatesPlan.delivered, 1, 'MCP plan_list delivered === 1');
    assert.equal(mcpStatesPlan.unconfirmed, 2, 'MCP plan_list unconfirmed === 2');

    // Back to Inbox for failed Retry & Skip resolution checks
    await browser.click('[data-do="nav:Inbox"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox"', 'Returned to Inbox');

    // Resolve retryIssue via owner confirmation modal -> Authorize retry!
    const retryExpand = await browser.eval(`document.querySelector('[data-do="toggleCard:issue:${retryIssue.id}"]')?.getAttribute('aria-expanded')`);
    if (retryExpand !== 'true') await browser.click(`[data-do="toggleCard:issue:${retryIssue.id}"]`);
    await browser.click(`[data-do="openDeliveryResolve:${retryIssue.delivery_id}:retry"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Authorize delivery retry?")', 'Retry authorization modal');
    await browser.click(`[data-do="confirmDeliveryResolve:${retryIssue.delivery_id}:retry"]`);
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="toggleCard:issue:${retryIssue.id}"]')`, 'Retry issue cleared from Inbox');

    // Resolve skipIssue via owner confirmation modal -> Skip message!
    const skipExpand = await browser.eval(`document.querySelector('[data-do="toggleCard:issue:${skipIssue.id}"]')?.getAttribute('aria-expanded')`);
    if (skipExpand !== 'true') await browser.click(`[data-do="toggleCard:issue:${skipIssue.id}"]`);
    await browser.click(`[data-do="openDeliveryResolve:${skipIssue.delivery_id}:not_delivered"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Skip failed delivery?")', 'Skip authorization modal');
    await browser.click(`[data-do="confirmDeliveryResolve:${skipIssue.delivery_id}:not_delivered"]`);
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="toggleCard:issue:${skipIssue.id}"]')`, 'Skipped issue cleared from Inbox');

    // Verify MCP delivery_issues agrees both issues are cleared.
    assert.equal((await mcp('delivery_issues', { plan_id: skipPlan.id })).issues.length, 0, 'Skipped issue cleared in MCP');
    const skipHistory = await mcp('delivery_history', { plan_id: skipPlan.id });
    assert.equal(skipHistory.deliveries[0].status, 'failed');
    assert.ok(skipHistory.deliveries[0].resolved_at, 'Skipped delivery has resolved_at');

    // 3. Settings -> Accounts & Unipile: daily_limit edit, raw-secret refusal, allowlist readiness & live lock!
    await browser.click('[data-do="nav:Settings"]');
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Simulation Desk")', 'Accounts & Unipile tab');

    // Edit simulation sender daily_limit from 50 -> 12
    await browser.click(`[data-do="editSender:${simSender.id}"]`);
    await browser.waitFor('!!document.getElementById("senderForm")', 'Edit sender form');
    await browser.type('#senderForm input[name="daily_limit"]', '12');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Limit: 12/24h")', 'Updated daily limit shown');
    const mcpSim = (await mcp('sender_list')).senders.find(s => s.id === simSender.id);
    assert.equal(mcpSim.daily_limit, 12, 'MCP sender_list reflects updated daily_limit');

    // Add Unipile email sender: verify enabled stays disabled, raw secret rejected, and non-allowlisted alias blocked!
    await browser.click('[data-do="newSender"]');
    await browser.waitFor('!!document.getElementById("senderForm")', 'Add sender form');
    await browser.type('#senderForm input[name="name"]', 'Unipile Founders Mail');
    await browser.type('#senderProvider', 'unipile');
    const isEnabledDisabled = await browser.eval('document.getElementById("senderEnabled").disabled && !document.getElementById("senderEnabled").checked');
    assert.equal(isEnabledDisabled, true, 'Unipile sender enabled checkbox stays disabled & unchecked');
    await browser.type('#senderForm input[name="address"]', SENDER_ADDRESS);
    await browser.type('#senderForm input[name="daily_limit"]', '45');
    await browser.type('#senderForm input[name="credential_ref"]', 'sk_live_raw_secret_rejected');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('document.getElementById("formError").textContent.includes("Never paste a secret")', 'Raw secret rejected in sender form');

    await browser.type('#senderForm input[name="credential_ref"]', 'env:UNIPILE_UI_TEST_API_KEY');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('document.getElementById("formError").textContent.includes("env:UNIPILE_<ALIAS>")', 'Suffixed _API_KEY alias rejected in sender form');

    await browser.type('#senderForm input[name="credential_ref"]', 'env:UNIPILE_' + 'A'.repeat(81));
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("formError").textContent.includes("Never paste a secret")', 'Oversized Unipile alias refused');

    // First register a non-allowlisted alias and confirm readiness fails closed in UI.
    await browser.type('#senderForm input[name="credential_ref"]', 'env:UNIPILE_UNLISTED');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Unipile Founders Mail")', 'Unipile sender card rendered');

    const uniSenderId = await browser.eval(`document.querySelector('.sender-card[data-sender-id]')?.dataset.senderId`);
    assert.ok(uniSenderId, 'Unipile sender card has data-sender-id');

    const unlistedCard = await browser.eval(`(() => {
      const card = document.querySelector('[data-sender-id="${uniSenderId}"]');
      const connectBtn = card?.querySelector('[data-do="unipileConnect:${uniSenderId}"]');
      return { text: card?.innerText || '', connectDisabled: Boolean(connectBtn?.disabled) };
    })()`);
    assert.ok(unlistedCard.text.includes('Alias not allowlisted'), 'Non-allowlisted alias chip shown');
    assert.ok(unlistedCard.text.includes('COMET_UNIPILE_WORKSPACE_ALLOWLIST'), 'Allowlist blocker guidance shown');
    assert.equal(unlistedCard.connectDisabled, true, 'Connect disabled until alias is allowlisted');

    // Switch sender credential_ref to the workspace-allowlisted alias.
    await browser.click(`[data-do="editSender:${uniSenderId}"]`);
    await browser.waitFor('!!document.getElementById("senderForm")', 'Edit Unipile sender form');
    await browser.type('#senderForm input[name="credential_ref"]', ALLOWED_ALIAS);
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector('[data-sender-id="${uniSenderId}"]')?.innerText.includes("Alias allowlisted")`, 'Workspace-allowlisted alias ready');

    // Refresh Unipile status (unipile_account_list) + Readiness & details (unipile_account_get): ZERO provider HTTP calls!
    await browser.click('[data-do="refreshUnipileAccounts"]');
    await sleep(200);
    await browser.click(`[data-do="unipileInspect:${uniSenderId}"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Bulk newsletter broadcast")', 'Unipile readiness details modal');
    const inspectBeforeText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(inspectBeforeText.includes('Alias allowlisted') && inspectBeforeText.includes('Yes'), 'Readiness modal reports allowlisted alias');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Readiness modal closed');
    assert.equal(mock.state.requests.length, 0, 'Zero provider HTTP calls from refresh or readiness inspect');

    // 4. Connect Unipile account via Hosted Auth + real signed /webhooks/unipile/hosted-auth callback + Refresh UI!
    await browser.click(`[data-do="unipileConnect:${uniSenderId}"]`);
    await browser.waitFor('!!document.getElementById("unipileConnectForm")', 'Unipile connect modal');
    const connectFormCheck = await browser.eval(`(() => {
      const f = document.getElementById('unipileConnectForm');
      return {
        text: f.innerText,
        hasPerReqUrls: Boolean(f.querySelector('input[name="notify_url"], input[name="success_redirect_url"], input[name="failure_redirect_url"]'))
      };
    })()`);
    assert.ok(connectFormCheck.text.includes(SENDER_ADDRESS), 'Connect modal shows expected sender address');
    assert.equal(connectFormCheck.hasPerReqUrls, false, 'Connect modal omits server-only callback/redirect URL inputs');

    const stateUrl = new URL('/api/console/state', BASE_URL).href;
    const modalRefreshSel = `#pop [data-do="refreshHostedAuthStatus:${uniSenderId}"]`;
    const cardSel = `[data-sender-id="${uniSenderId}"]`;
    const cardRefreshSel = `${cardSel} [data-do="refreshHostedAuthStatus:${uniSenderId}"]`;

    // Hold the post-mutation /api/console/state refresh deterministically to verify ONLY the modal
    // refresh button stays disabled while runMutation settles, and restores once settled.
    const connectStateGate = await browser.holdNextRequest(stateUrl);
    try {
      await browser.click('#unipileConnectForm button[type="submit"]');
      await connectStateGate.waitUntilPaused();
      await browser.waitFor(`!!document.getElementById("hostedAuthStatus") && document.getElementById("pop").innerText.includes("/hosted-wizard/create")`, 'Hosted Auth connect link and callback status displayed');

      // Confirm obsolete manual token/account ID form is gone and ONLY the modal refresh button is disabled while settling.
      const hostedModalCheck = await browser.eval(`(() => {
        const pop = document.getElementById('pop');
        const refreshBtn = pop.querySelector('[data-do="refreshHostedAuthStatus:${uniSenderId}"]');
        const otherButtons = [...pop.querySelectorAll('button')].filter(b => b !== refreshBtn);
        return {
          hasManualForm: Boolean(pop.querySelector('#unipileCompleteForm, input[name="provider_account_id"], input[name="state_token"]')),
          hasRefreshBtn: Boolean(refreshBtn),
          refreshDisabled: Boolean(refreshBtn?.disabled),
          otherButtonCount: otherButtons.length,
          anyOtherDisabled: otherButtons.some(b => b.disabled)
        };
      })()`);
      assert.equal(hostedModalCheck.hasManualForm, false, 'No manual Unipile token/account ID completion form');
      assert.equal(hostedModalCheck.hasRefreshBtn, true, 'Hosted Auth modal offers Refresh Hosted Auth status button');
      assert.equal(hostedModalCheck.refreshDisabled, true, 'Hosted Auth modal refresh button stays disabled while mutation settles');
      assert.ok(hostedModalCheck.otherButtonCount >= 3, 'Hosted Auth modal keeps Copy link and Close controls present');
      assert.equal(hostedModalCheck.anyOtherDisabled, false, 'Only the Hosted Auth modal refresh button is disabled while mutation settles');
    } finally {
      await connectStateGate.release();
    }

    // Verify Comet called the local mock with server-configured notify_url and single-use state token in `name`.
    assert.equal(mock.state.hostedLinks.length, 1, 'One Hosted Auth link created');
    const createLink = mock.state.hostedLinks[0];
    assert.equal(createLink.flow, 'create');
    assert.equal(createLink.notifyUrl, EXPECTED_NOTIFY_URL, 'Server-configured notify_url sent to Unipile');
    assert.ok(createLink.stateToken.startsWith('uni_') && createLink.stateToken.length >= 32, 'High-entropy state token sent in name');

    // Wait for the actual enabled dialog refresh button after mutation settles, then click it.
    await browser.waitFor(
      `Boolean(document.querySelector(${JSON.stringify(modalRefreshSel + ':not(:disabled)')}))`,
      'Enabled Hosted Auth modal refresh button after mutation settles'
    );
    const reqCountBeforeRefresh = mock.state.requests.length;
    await browser.click(`${modalRefreshSel}:not(:disabled)`);
    await browser.waitFor(
      `document.getElementById("hostedAuthStatus")?.innerText.includes("Still awaiting authenticated Hosted Auth callback") && Boolean(document.querySelector(${JSON.stringify(modalRefreshSel + ':not(:disabled)')}))`,
      'Pending callback status after refresh'
    );
    assert.equal(mock.state.requests.length, reqCountBeforeRefresh, 'Zero provider HTTP calls when refreshing pending Hosted Auth status');

    // Real /webhooks/unipile/hosted-auth negative check 1: bad alias signature rejected (401, zero provider calls).
    const createPayload = {
      status: 'CREATION_SUCCESS',
      account_id: mock.state.accountId,
      name: createLink.stateToken
    };
    const badSig = await postHostedAuthCallback(createPayload, {
      signatureSecret: 'wrong-fictional-alias-secret-0001'
    });
    assert.equal(badSig.status, 401, `Bad signature must return 401, got ${badSig.status}: ${JSON.stringify(badSig.body)}`);
    assert.equal(mock.state.requests.length, reqCountBeforeRefresh, 'Bad signature triggers zero provider lookups');

    // Real /webhooks/unipile/hosted-auth negative check 2: wrong Unipile-Auth header rejected (401, zero provider calls).
    if (HOSTED_AUTH_HEADER) {
      const badAuth = await postHostedAuthCallback(createPayload, {
        authHeader: 'wrong-fictional-hosted-auth-header-0001'
      });
      assert.equal(badAuth.status, 401, `Wrong Unipile-Auth must return 401, got ${badAuth.status}: ${JSON.stringify(badAuth.body)}`);
      assert.equal(mock.state.requests.length, reqCountBeforeRefresh, 'Wrong Unipile-Auth triggers zero provider lookups');
    }

    // Real /webhooks/unipile/hosted-auth negative check 3: mismatched mailbox identity rejected (409) and session stays open!
    mock.state.mailIdentity = 'other-mailbox@example.invalid';
    const mismatchCb = await postHostedAuthCallback(createPayload);
    assert.equal(mismatchCb.status, 409, `Mismatched mailbox identity must return 409, got ${mismatchCb.status}: ${JSON.stringify(mismatchCb.body)}`);
    await browser.click(`${modalRefreshSel}:not(:disabled)`);
    await browser.waitFor(
      `document.getElementById("pop").open && document.getElementById("hostedAuthStatus")?.innerText.includes("Still awaiting authenticated Hosted Auth callback") && Boolean(document.querySelector(${JSON.stringify(modalRefreshSel + ':not(:disabled)')}))`,
      'Session still pending after identity mismatch'
    );

    // Real /webhooks/unipile/hosted-auth positive completion with matching sender address identity!
    mock.state.mailIdentity = SENDER_ADDRESS;
    const processedCb = await postHostedAuthCallback(createPayload);
    assert.equal(processedCb.status, 200, `Valid signed callback must return 200, got ${processedCb.status}: ${JSON.stringify(processedCb.body)}`);
    assert.deepEqual(processedCb.body, { ok: true, outcome: 'processed' });

    // Idempotent duplicate replay returns duplicate with zero extra provider HTTP calls.
    const reqCountAfterCreateCb = mock.state.requests.length;
    const dupCb = await postHostedAuthCallback(createPayload);
    assert.equal(dupCb.status, 200, `Duplicate callback must return 200, got ${dupCb.status}: ${JSON.stringify(dupCb.body)}`);
    assert.deepEqual(dupCb.body, { ok: true, outcome: 'duplicate' });
    assert.equal(mock.state.requests.length, reqCountAfterCreateCb, 'Duplicate callback makes zero provider calls');

    // Click Refresh Hosted Auth status in modal -> closes modal and renders Connected + Account ready!
    await browser.click(`${modalRefreshSel}:not(:disabled)`);
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector(${JSON.stringify(cardSel)})?.innerText.includes("Account ready")`, 'Connected & Account ready after callback refresh');
    assert.equal(mock.state.requests.length, reqCountAfterCreateCb, 'Refreshing completed Hosted Auth status makes zero provider calls');

    // Confirm live lock is STILL active even after connecting, and verified identity appears in Readiness & details!
    await browser.screenshot('owner-unipile-connected.png');
    const cardConnected = await browser.eval(`document.querySelector('[data-sender-id="${uniSenderId}"]')?.innerText || ""`);
    assert.ok(
      cardConnected.includes('Connected') &&
      cardConnected.includes('Disabled') &&
      cardConnected.includes('Delivery locked (live off)') &&
      cardConnected.includes('Alias allowlisted'),
      'Connected card preserves live lock and allowlisted status'
    );

    await browser.click(`[data-do="unipileInspect:${uniSenderId}"]`);
    await browser.waitFor(`document.getElementById("pop").open && document.getElementById("pop").innerText.includes(${JSON.stringify(SENDER_ADDRESS)})`, 'Verified identity shown in readiness modal');
    const inspectAfterText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(inspectAfterText.includes('Verified identity') && inspectAfterText.includes('Completed'), 'Readiness modal shows verified identity and completed session');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Readiness modal closed');

    const mcpAfterConnect = await mcp('sender_list');
    assert.equal(mcpAfterConnect.live_senders, 0, 'live_senders remains 0');
    assert.equal(mcpAfterConnect.external_delivery, false, 'external_delivery remains false');
    const mcpUni = mcpAfterConnect.senders.find(s => s.id === uniSenderId);
    assert.equal(mcpUni.account_ready, true, 'MCP sender_list sees account_ready=true');
    assert.equal(mcpUni.credentials_configured, true, 'MCP sender_list sees credentials_configured=true');
    assert.equal(mcpUni.ready_for_delivery, false, 'MCP sender_list keeps ready_for_delivery=false');
    const mcpJson = JSON.stringify(mcpAfterConnect);
    assert.ok(!mcpJson.includes('UNIPILE_UI_TEST') && !mcpJson.includes(mock.state.accountId), 'MCP sender_list never leaks alias or provider account ID');

    // 5. Sync error visibility & dismiss on transient provider outage!
    mock.state.failNextGet = true;
    await browser.click(`[data-do="unipileSync:${uniSenderId}"]`);
    await browser.waitFor(`document.querySelector('[data-sender-id="${uniSenderId}"]')?.innerText.includes("Sync failed:")`, 'Inline sync error displayed on card');
    // Clear the expected 400 network log entry from the intentional sync-outage test above.
    browser.errors = browser.errors.filter(e => !e.includes('400 (Bad Request)'));
    await browser.click(`[data-do="dismissUnipileErr:${uniSenderId}"]`);
    await browser.waitFor(`!document.querySelector('[data-sender-id="${uniSenderId}"]')?.innerText.includes("Sync failed:")`, 'Inline sync error dismissed');

    // 6. Sync observes CREDENTIALS -> Reconnect required -> Reconnect via real signed callback + card Refresh UI!
    mock.state.accountStatus = 'CREDENTIALS';
    await browser.click(`[data-do="unipileSync:${uniSenderId}"]`);
    await browser.waitFor(`document.querySelector('[data-sender-id="${uniSenderId}"]')?.innerText.includes("Reconnect required")`, 'Sync detected CREDENTIALS -> Reconnect required');

    mock.state.accountStatus = 'OK';
    await browser.click(`[data-do="unipileReconnect:${uniSenderId}"]`);
    await browser.waitFor('!!document.getElementById("unipileReconnectForm")', 'Unipile reconnect modal');
    const reconnectFormCheck = await browser.eval(`(() => {
      const f = document.getElementById('unipileReconnectForm');
      return {
        text: f.innerText,
        hasPerReqUrls: Boolean(f.querySelector('input[name="notify_url"], input[name="success_redirect_url"], input[name="failure_redirect_url"]'))
      };
    })()`);
    assert.ok(reconnectFormCheck.text.includes(SENDER_ADDRESS), 'Reconnect modal shows expected sender address');
    assert.equal(reconnectFormCheck.hasPerReqUrls, false, 'Reconnect modal omits server-only callback/redirect URL inputs');

    const reconnectStateGate = await browser.holdNextRequest(stateUrl);
    try {
      await browser.click('#unipileReconnectForm button[type="submit"]');
      await reconnectStateGate.waitUntilPaused();
      await browser.waitFor('!!document.getElementById("hostedAuthStatus") && document.getElementById("pop").innerText.includes("/hosted-wizard/reconnect")', 'Hosted Auth reconnect link displayed');
      const reconnectModalCheck = await browser.eval(`(() => {
        const pop = document.getElementById('pop');
        const refreshBtn = pop.querySelector('[data-do="refreshHostedAuthStatus:${uniSenderId}"]');
        const otherButtons = [...pop.querySelectorAll('button')].filter(b => b !== refreshBtn);
        return {
          hasManualForm: Boolean(pop.querySelector('#unipileCompleteForm')),
          hasRefreshBtn: Boolean(refreshBtn),
          refreshDisabled: Boolean(refreshBtn?.disabled),
          otherButtonCount: otherButtons.length,
          anyOtherDisabled: otherButtons.some(b => b.disabled)
        };
      })()`);
      assert.equal(reconnectModalCheck.hasManualForm, false, 'Reconnect modal has no manual completion form');
      assert.equal(reconnectModalCheck.hasRefreshBtn, true, 'Reconnect modal offers Refresh Hosted Auth status button');
      assert.equal(reconnectModalCheck.refreshDisabled, true, 'Reconnect modal refresh button stays disabled while mutation settles');
      assert.ok(reconnectModalCheck.otherButtonCount >= 3, 'Reconnect modal keeps Copy link and Close controls present');
      assert.equal(reconnectModalCheck.anyOtherDisabled, false, 'Only the reconnect modal refresh button is disabled while mutation settles');

      // Close modal while settling before callback to verify Close remains usable and card readiness settles cleanly.
      await browser.click('#pop [data-do="closeDialog"]');
      await browser.waitFor('!document.getElementById("pop").open', 'Reconnect Hosted Auth modal closed');
    } finally {
      await reconnectStateGate.release();
    }

    assert.equal(mock.state.hostedLinks.length, 2, 'Second Hosted Auth link created for reconnect');
    const reconnectLink = mock.state.hostedLinks[1];
    assert.equal(reconnectLink.flow, 'reconnect');
    assert.equal(reconnectLink.reconnectAccount, mock.state.accountId, 'Reconnect passes target provider account ID');
    assert.equal(reconnectLink.notifyUrl, EXPECTED_NOTIFY_URL, 'Reconnect sends server-configured notify_url');
    assert.ok(reconnectLink.stateToken.startsWith('uni_') && reconnectLink.stateToken !== createLink.stateToken, 'Fresh single-use reconnect state token');

    await browser.waitFor(`(() => {
      const card = document.querySelector(${JSON.stringify(cardSel)});
      return Boolean(
        card &&
        card.innerText.includes('1 pending session') &&
        card.querySelector(${JSON.stringify(`[data-do="refreshHostedAuthStatus:${uniSenderId}"]:not(:disabled)`)})
      );
    })()`, 'Reconnect card ready with pending session and refresh button');
    const pendingCardCheck = await browser.eval(`(() => {
      const card = document.querySelector(${JSON.stringify(cardSel)});
      return {
        hasCompleteBtn: Boolean(card?.querySelector('[data-do^="unipileCompleteOpen:"]')),
        hasCardRefreshBtn: Boolean(card?.querySelector('[data-do="refreshHostedAuthStatus:${uniSenderId}"]:not(:disabled)')),
        text: card?.innerText || ''
      };
    })()`);
    assert.equal(pendingCardCheck.hasCompleteBtn, false, 'Card has no obsolete Complete session button');
    assert.equal(pendingCardCheck.hasCardRefreshBtn, true, 'Card shows Refresh Hosted Auth status while session is open');
    assert.ok(pendingCardCheck.text.includes('1 pending session'), 'Card displays open session chip');

    // Deliver signed RECONNECTED callback to real /webhooks/unipile/hosted-auth.
    const reconnectCb = await postHostedAuthCallback({
      status: 'RECONNECTED',
      account_id: mock.state.accountId,
      name: reconnectLink.stateToken
    });
    assert.equal(reconnectCb.status, 200, `Reconnect callback must return 200, got ${reconnectCb.status}: ${JSON.stringify(reconnectCb.body)}`);
    assert.deepEqual(reconnectCb.body, { ok: true, outcome: 'processed' });

    // Click card-level Refresh Hosted Auth status -> updates card back to Account ready!
    const reqCountAfterReconnectCb = mock.state.requests.length;
    await browser.click(`${cardRefreshSel}:not(:disabled)`);
    await browser.waitFor(`document.querySelector(${JSON.stringify(cardSel)})?.innerText.includes("Account ready") && !document.querySelector(${JSON.stringify(cardSel)})?.innerText.includes("pending session")`, 'Reconnected back to Account ready via card refresh');
    assert.equal(mock.state.requests.length, reqCountAfterReconnectCb, 'Card refresh makes zero provider HTTP calls');

    // 7. Mobile viewport check (390x844) on Settings -> Accounts & Unipile: zero horizontal overflow!
    await browser.setViewport(390, 844, true);
    const mobileOverflow = await browser.eval('document.documentElement.scrollWidth > document.documentElement.clientWidth');
    assert.equal(mobileOverflow, false, 'Mobile Settings Accounts & Unipile has zero horizontal overflow');
    await browser.setViewport(1280, 860, false);

    // 8. Disconnect account via confirmation modal -> Disconnected / Deleted!
    await browser.click(`[data-do="unipileDisconnect:${uniSenderId}"]`);
    await browser.waitFor('!!document.getElementById("unipileDisconnectForm") && document.getElementById("pop").innerText.includes("invalidates approved outreach plans")', 'Disconnect confirmation modal');
    await browser.click('#unipileDisconnectForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector('[data-sender-id="${uniSenderId}"]')?.innerText.includes("Disconnected")`, 'Account disconnected');

    // Verify all mock provider endpoints exercised strictly on local 127.0.0.1!
    const paths = mock.state.requests.map(r => `${r.method} ${r.path}`);
    assert.ok(paths.includes('POST /api/v1/hosted/accounts/link'), 'Hosted Auth link called');
    assert.ok(paths.includes(`GET /api/v1/accounts/${mock.state.accountId}`), 'Account sync/get called');
    assert.ok(paths.includes(`DELETE /api/v1/accounts/${mock.state.accountId}`), 'Account disconnect/delete called');

    assert.deepEqual(browser.errors, [], `Uncaught browser errors: ${browser.errors.join('; ')}`);
    console.log('ALL OWNER BINDING BROWSER E2E CHECKS PASSED (delivery issues + owner resolution + daily_limit + Unipile allowlist/signed hosted-auth callback/identity/refresh/sync/errors/reconnect/disconnect + live lock + mobile)');
  } finally {
    await browser.close();
    mock.server.closeAllConnections?.();
    await new Promise(resolve => mock.server.close(resolve));
  }
}

run().catch(err => {
  console.error('OWNER BINDING E2E FAILED:', err);
  process.exit(1);
});
