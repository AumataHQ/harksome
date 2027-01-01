#!/usr/bin/env node
/**
 * Real headless Chrome E2E verification for Comet's six-screen owner console.
 * Uses Node 24 built-in WebSocket + fetch against Chrome DevTools Protocol (no npm packages).
 * Tests empty workspace, populated workspace, keyboard nav, search, back navigation,
 * desktop & phone (390x844) layouts, simulation visibility, and live MCP state parity.
 */

import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import assert from 'node:assert/strict';

const BASE_URL = process.env.COMET_URL;
const HUMAN = process.env.COMET_HUMAN;
const AGENT = process.env.COMET_AGENT;
const SECOND_AGENT = process.env.COMET_SECOND_AGENT;
const EMPTY_HUMAN = process.env.COMET_OTHER_HUMAN;
const SHOTS_DIR = process.env.COMET_SHOTS_DIR || '';
const CHROME_BIN = process.env.CHROME_BIN || 'google-chrome';

if (!BASE_URL || !HUMAN || !AGENT || !EMPTY_HUMAN) {
  console.error('Set COMET_URL, COMET_HUMAN, COMET_AGENT, COMET_OTHER_HUMAN');
  process.exit(2);
}

let parsedBase;
try {
  parsedBase = new URL(BASE_URL);
} catch {
  console.error(`Invalid COMET_URL: ${BASE_URL}`);
  process.exit(2);
}
const LOOPBACK_HOSTS = new Set(['127.0.0.1', '::1', '[::1]', 'localhost']);
if (
  parsedBase.protocol !== 'http:' ||
  !LOOPBACK_HOSTS.has(parsedBase.hostname) ||
  (parsedBase.pathname !== '/' && parsedBase.pathname !== '') ||
  parsedBase.username ||
  parsedBase.password ||
  parsedBase.search ||
  parsedBase.hash
) {
  console.error(`Refusing to run against non-loopback COMET_URL: ${BASE_URL}`);
  process.exit(2);
}
const ORIGIN = parsedBase.origin;

const uid = () => crypto.randomUUID();
const sleep = ms => new Promise(r => setTimeout(r, ms));

async function mcp(name, args = {}, token = AGENT) {
  const resp = await fetch(ORIGIN + '/mcp', {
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
  const resp = await fetch(ORIGIN + '/api/command', {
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

  async waitFor(expr, label = expr, timeoutMs = 8000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const val = await this.eval(expr);
      if (val) return val;
      await sleep(50);
    }
    const bodyText = await this.eval('document.body.innerText.slice(0, 600)');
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
    await sleep(100);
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

  async pressKey(key, modifiers = 0) {
    await this.send('Input.dispatchKeyEvent', { type: 'keyDown', key, modifiers });
    await this.send('Input.dispatchKeyEvent', { type: 'keyUp', key, modifiers });
    await sleep(80);
  }

  async screenshot(name) {
    if (!SHOTS_DIR) return;
    mkdirSync(SHOTS_DIR, { recursive: true });
    const { data } = await this.send('Page.captureScreenshot', { format: 'png' });
    writeFileSync(join(SHOTS_DIR, name), Buffer.from(data, 'base64'));
  }

  async close() {
    try { this.ws.close(); } catch {}
    try { this.proc.kill('SIGTERM'); } catch {}
    await sleep(150);
    try { rmSync(this.userDataDir, { recursive: true, force: true }); } catch {}
  }
}

async function launchChrome() {
  const port = 19222 + Math.floor(Math.random() * 1000);
  const userDataDir = mkdtempSync(join(tmpdir(), 'comet-chrome-'));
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
  proc.on('error', err => {
    console.error(`Failed to launch browser (${CHROME_BIN}): ${err.message}`);
  });

  let wsUrl = null;
  for (let i = 0; i < 60; i++) {
    try {
      const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
      const page = targets.find(t => t.type === 'page' && t.webSocketDebuggerUrl);
      if (page) { wsUrl = page.webSocketDebuggerUrl; break; }
    } catch {}
    await sleep(100);
  }
  assert.ok(wsUrl, `Failed to connect to headless browser (${CHROME_BIN}) DevTools`);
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

async function seedRichWorkspace() {
  const me = await mcp('identity');
  assert.equal(me.external_delivery, false, 'Refusing non-simulation server');
  await ownerCmd('agent_set', {
    id: me.id, enabled: true, can_write: true, can_publish: true, send_mode: 'review'
  });

  // Fictional contacts
  const priya = await mcpMutate('contact_create', {
    name: 'Priya Shah', email: 'priya-' + uid().slice(0, 6) + '@juniper.invalid',
    company: 'Juniper Works', notes: 'Needs a one-page onboarding plan before Monday.'
  });
  const jamie = await mcpMutate('contact_create', {
    name: 'Jamie Chen', email: 'jamie-' + uid().slice(0, 6) + '@atlas.invalid',
    company: 'Atlas Grove', notes: 'Asked about pricing for a 25-person team.'
  });
  const sam = await mcpMutate('contact_create', {
    name: 'Sam Rivera', email: 'sam-' + uid().slice(0, 6) + '@northline.invalid',
    company: 'Northline IT', notes: 'Prefers a short call on Thursday.'
  });
  const avery = await mcpMutate('contact_create', {
    name: 'Avery Brooks', email: 'avery-' + uid().slice(0, 6) + '@lakeview.invalid',
    company: 'Lakeview IT', notes: 'Asked to pause all communication.'
  });
  await ownerCmd('contact_update', { id: avery.id, version: avery.version, suppressed: true });

  // Channel addresses + consent + inbound replies + memory
  await ownerCmd('contact_address_set', {
    contact_id: priya.id, version: priya.version, channel: 'linkedin', address: 'fictional-priya'
  });
  await ownerCmd('inbound_record', {
    contact_id: priya.id, body: 'Could you email me a one-page plan I can share with the team before Monday?'
  });
  await ownerCmd('inbound_record', {
    contact_id: jamie.id, body: 'Could you share a quote for 25 seats for next quarter?'
  });
  await mcpMutate('memory_add', {
    contact_id: priya.id, category: 'preference', text: 'Wants bullet points ready to forward internally.', source: 'Intro call'
  });

  const priyaCur = (await mcp('contact_context', { id: priya.id })).contact;
  const jamieCur = (await mcp('contact_context', { id: jamie.id })).contact;

  for (const who of [priyaCur, sam]) {
    await ownerCmd('subscription_set', {
      contact_id: who.id, topic: 'product notes', subscribed: true, evidence: 'Opted in via fictional onboarding form'
    });
  }

  // Goal
  await ownerCmd('goal_save', {
    actor_id: me.id,
    title: 'Help new teams get started',
    notes: 'Give interested teams a clear next step. Ask before quoting prices.'
  });

  // Pipeline records: Companies + Deals + Task linked to people
  const juniperCo = await mcpMutate('record_save', {
    kind: 'company', title: 'Juniper Works', stage: 'Prospect', contact_ids: [priyaCur.id]
  });
  const atlasCo = await mcpMutate('record_save', {
    kind: 'company', title: 'Atlas Grove', stage: 'Prospect', contact_ids: [jamieCur.id]
  });
  const juniperDeal = await mcpMutate('record_save', {
    kind: 'deal', title: 'Juniper Works onboarding', stage: 'In discussion',
    parent_id: juniperCo.id, contact_ids: [priyaCur.id],
    notes: 'One-page plan for the first week.', properties: { seats: 12, currency: 'USD' }
  });
  await mcpMutate('record_save', {
    kind: 'deal', title: 'Atlas Grove team plan', stage: 'Pricing inquiry',
    parent_id: atlasCo.id, contact_ids: [jamieCur.id],
    notes: 'Comparing options for 25 seats.', properties: { seats: 25, currency: 'USD' }
  });

  // One-off pending drafts
  const draftApprove = await mcpMutate('message_send', {
    contact_id: priyaCur.id, version: priyaCur.version,
    subject: 'Your first week with Harksome',
    body: 'Hi Priya,\n\nHere is a one-page onboarding plan you can share with Juniper Works.\n\nBest,\nOwner'
  });
  const draftDecline = await mcpMutate('message_send', {
    contact_id: jamieCur.id, version: jamieCur.version,
    subject: 'A quote for 25 people',
    body: 'Hi Jamie,\n\nI can put together a quote for 25 people. Monthly or annual?\n\nBest,\nOwner'
  });

  // Newsletter edition pending review
  const edition = await mcpMutate('newsletter_publish', {
    topic: 'product notes',
    subject: 'A shorter handoff between teammates',
    body: 'Hi there,\n\nThree questions make handoffs effortless. Unsubscribe anytime.',
    max_recipients: 10
  });

  // Senders (Simulation + disabled Unipile) + Campaign + Audience + Individual Plan
  const emailSender = await ownerCmd('sender_save', {
    name: 'Founders desk', channel: 'email', address: 'desk-' + uid().slice(0, 6) + '@comet.invalid'
  });
  await ownerCmd('sender_save', {
    name: 'Unipile LinkedIn', channel: 'linkedin', address: 'fictional-desk-' + uid().slice(0, 6),
    provider: 'unipile', credential_ref: 'env:UNIPILE_TEST_KEY', enabled: false
  });
  const audience = await mcpMutate('audience_save', {
    name: 'Spring onboarding cohort',
    contact_ids: [priyaCur.id, sam.id, avery.id]
  });
  const campaign = await mcpMutate('campaign_save', {
    name: 'First-week check-ins',
    audience_id: audience.id,
    brief: 'Tailored follow-up for teams evaluating Harksome.',
    status: 'active'
  });
  const plan = await mcpMutate('plan_save', {
    campaign_id: campaign.id,
    contact_id: sam.id,
    contact_version: sam.version,
    time_zone: 'America/New_York',
    window_start: '09:00',
    window_end: '17:00',
    weekdays: [1, 2, 3, 4, 5],
    stop_on: ['reply', 'opt_out', 'suppressed', 'meeting'],
    touches: [{
      channel: 'email',
      sender_id: emailSender.id,
      subject: 'Thursday morning call',
      body: 'Hi Sam,\n\nWould 10 a.m. Thursday work for a short call?',
      due_at: '2031-03-04T15:00:00Z'
    }]
  });

  return { priya: priyaCur, jamie: jamieCur, sam, avery, juniperDeal, draftApprove, draftDecline, edition, campaign, plan };
}

// Real owner forms against the Rust API, with simulated accounts and no provider routes.
async function verifyOutreach() {
  const me = await mcp('identity');
  const status = await mcp('outreach_status');
  assert.equal(me.external_delivery, false);
  assert.equal(status.prospects_enabled, false);
  assert.equal(status.resend_ready, false);
  assert.equal('ses_ready' in status, false);
  assert.equal(status.autonomy_enabled, true);
  await ownerCmd('agent_set', { id: me.id, enabled: true, can_write: true, can_publish: true, send_mode: 'allow' });
  const person = await mcpMutate('contact_create', { name: 'Test Member', email: 'test-member@example.invalid' });
  const mail = await ownerCmd('sender_save', { name: 'Test mail', channel: 'email', address: 'test-mail@example.invalid' });
  const li = await ownerCmd('sender_save', { name: 'Test LinkedIn', channel: 'linkedin', address: 'fictional-linkedin' });
  await ownerCmd('contact_address_set', { contact_id: person.id, version: person.version, channel: 'linkedin', address: 'ACoTestMember01' });
  const current = (await mcp('contact_context', { id: person.id })).contact;
  const audience = await mcpMutate('audience_save', { name: 'Members', contact_ids: [person.id] });
  const campaign = await mcpMutate('campaign_save', { audience_id: audience.id, name: 'Outreach test', status: 'active' });
  const invitation = await mcpMutate('linkedin_invitation_prepare', {
    contact_id: person.id, contact_version: current.version, sender_id: li.id,
    public_identifier: 'fictional-member', note_draft: 'An owner decides whether to connect.'
  });
  await ownerCmd('subscription_set', { contact_id: person.id, topic: 'weekly', subscribed: true, evidence: 'Test fixture' });
  const edition = await mcpMutate('newsletter_schedule', { topic: 'weekly', subject: 'Weekly notes', body: 'Hello {{name}}',
    scheduled_at: new Date(Date.now() + 86400000).toISOString(), max_recipients: 1 });
  const state = async () => (await (await fetch(ORIGIN + '/api/console/state', {
    headers: {Authorization: 'Bearer ' + HUMAN}
  })).json()).outreach;
  const browser = await launchChrome();
  const click = key => browser.click('[data-do="' + key + '"]');
  const submit = async selector => {
    await browser.click(selector);
    await browser.waitFor('!document.getElementById("pop").open || !!document.getElementById("formError")?.textContent', 'owner response');
    assert.equal(await browser.eval('document.getElementById("formError")?.textContent || ""'), '');
    await browser.waitFor('!document.getElementById("pop").open', 'dialog closed');
  };
  try {
    await browser.setViewport(1280, 900, false);
    await browser.goto(ORIGIN + '/');
    await browser.type('#token', HUMAN);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('!document.getElementById("shell").hidden', 'owner signed in');
    await click('nav:Settings');
    await browser.waitFor('!!document.getElementById("autonomyModeGroup")', 'Autonomy selector visible');
    const supportsAutonomyModes = 'autonomy_mode' in (await mcp('identity'));

    // Verify Settings autonomy mode confirmation + persistence across full browser reload!
    await click('selectAutonomyMode:review');
    await browser.waitFor('document.getElementById("pop").open', 'Review confirmation modal');
    await submit('[data-do="applyPolicy"]');
    assert.equal((await mcp('identity')).send_mode, 'review');
    if (supportsAutonomyModes) assert.equal((await mcp('identity')).autonomy_mode, 'review');

    await browser.goto(ORIGIN + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell after Review');
    await click('nav:Settings');
    await browser.waitFor('document.querySelector(\'[data-autonomy-mode="review"]\')?.getAttribute("aria-checked") === "true"', 'Review persisted after reload');

    // Switch to Autonomous (or allow), confirm independent Blocked preserves override, then restore!
    await click('selectAutonomyMode:autonomous');
    await browser.waitFor('document.getElementById("pop").open', 'Autonomous confirmation modal');
    await submit('[data-do="applyPolicy"]');
    const idAuto = await mcp('identity');
    assert.equal(idAuto.send_mode, 'allow');
    if (supportsAutonomyModes) assert.equal(idAuto.autonomy_mode, 'autonomous');

    await click('toggleBlockMessaging');
    await browser.waitFor('document.getElementById("pop").open', 'Block confirmation modal');
    await submit('[data-do="applyPolicy"]');
    assert.equal((await mcp('identity')).send_mode, 'deny');
    await browser.goto(ORIGIN + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell while blocked');
    await click('nav:Settings');
    await browser.waitFor('document.getElementById("blockMessagingSwitch")?.getAttribute("aria-checked") === "true"', 'Independent block persisted after reload');

    await click('toggleBlockMessaging');
    await browser.waitFor('document.getElementById("pop").open', 'Unblock confirmation modal');
    await submit('[data-do="applyPolicy"]');
    const idUnblocked = await mcp('identity');
    if (supportsAutonomyModes) {
      assert.equal(idUnblocked.send_mode, 'allow');
      assert.equal(idUnblocked.autonomy_mode, 'autonomous');
      await click('selectAutonomyMode:campaign');
      await browser.waitFor('document.getElementById("pop").open', 'Campaign confirmation modal');
      await submit('[data-do="applyPolicy"]');
      const idCamp = await mcp('identity');
      assert.equal(idCamp.send_mode, 'allow');
      assert.equal(idCamp.autonomy_mode, 'campaign');
      await click('selectAutonomyMode:autonomous');
      await browser.waitFor('document.getElementById("pop").open', 'Autonomous restore modal');
      await submit('[data-do="applyPolicy"]');
      assert.equal((await mcp('identity')).autonomy_mode, 'autonomous');
    } else {
      assert.equal(idUnblocked.send_mode, 'review');
      await click('selectAutonomyMode:campaign');
      await browser.waitFor('document.getElementById("pop").open', 'Campaign confirmation modal');
      await submit('[data-do="applyPolicy"]');
      assert.equal((await mcp('identity')).send_mode, 'allow');
    }

    await click('setTab:3');
    await click('newGrant');
    await browser.eval(`(() => {
      const f = document.getElementById('grantForm');
      for (const [key,value] of Object.entries(${JSON.stringify({agent_id: me.id, campaign_id: campaign.id, channel: 'email', sender_id: mail.id})})) {
        const field = f.elements.namedItem(key);
        field.value = value;
        field.dispatchEvent(new Event('change', { bubbles: true }));
      }
    })()`);
    await submit('#grantForm button[type="submit"]');
    const [grant] = (await mcp('grant_list')).grants;
    assert.equal(grant.campaign_id, campaign.id);
    assert.equal(grant.max_new_contacts_per_day, 25);
    await click('editGrant:' + grant.id);
    await browser.type('#grantForm input[name="max_new_contacts_per_day"]', '12');
    await submit('#grantForm button[type="submit"]');
    assert.equal((await mcp('grant_list')).grants[0].max_new_contacts_per_day, 12);
    await click('revokeGrant:' + grant.id);
    await submit('#grantRevokeForm button[type="submit"]');
    assert.equal((await mcp('grant_list', {active_only: true})).grants.length, 0);

    if (supportsAutonomyModes && 'scope' in grant) {
      await click('newGrant');
      await browser.eval(`(() => {
        const f = document.getElementById('grantForm');
        for (const [key,value] of Object.entries(${JSON.stringify({agent_id: me.id, scope: 'standing', campaign_id: campaign.id, channel: 'email', sender_id: mail.id})})) {
          const field = f.elements.namedItem(key);
          field.value = value;
          field.dispatchEvent(new Event('change', { bubbles: true }));
        }
      })()`);
      await submit('#grantForm button[type="submit"]');
      const [standingGrant] = (await mcp('grant_list', {active_only: true})).grants;
      assert.equal(standingGrant.scope, 'standing');
      assert.equal(standingGrant.campaign_id, campaign.id);
      await browser.goto(ORIGIN + '/');
      await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell after standing grant');
      await click('nav:Settings');
      await click('setTab:3');
      await browser.waitFor('!!document.querySelector(\'[data-grant-scope="standing"]\')', 'Standing grant persisted after reload');
      await click('revokeGrant:' + standingGrant.id);
      await submit('#grantRevokeForm button[type="submit"]');
      assert.equal((await mcp('grant_list', {active_only: true})).grants.length, 0);
    }
    await click('nav:Inbox');
    const expand = async key => {
      const control = 'toggleCard:' + key;
      const expanded = await browser.eval(`document.querySelector('[data-do="${control}"]')?.getAttribute('aria-expanded')`);
      if (expanded !== 'true') await click(control);
    };
    await expand('outreach_invite:' + invitation.id);
    await click('openInviteRecord:' + invitation.id + ':sent');
    await browser.click('#confirmInviteSent');
    await submit('#inviteRecordSubmit');
    const outState = await state();
    assert.equal(outState.resend_ready, false);
    assert.equal('ses_ready' in outState, false);
    assert.equal(outState.invitations[0].status, 'sent');
    assert.equal(outState.editions[0].content_sha256, edition.content_sha256);
    await expand('outreach_edition:' + edition.id);
    await click('openNewsletterReject:' + edition.id);
    await submit('#newsletterAuthSubmit');
    assert.equal((await mcp('newsletter_report', {id: edition.id})).edition.status, 'rejected');
    assert.deepEqual(browser.errors, []);
    console.log('Real grant create, update, revoke and invitation handoff passed with external delivery off');
  } finally {
    await browser.close();
  }
}

// Saved provider requests are stubbed in the page, so no provider is contacted. The job list is
// reloaded while the request is still being saved; its controls must work once saving finishes.
async function verifyIntelligenceControls(browser, contactId) {
  await browser.eval(`(() => {
    const realFetch = apiFetch;
    const jobs = { intel: [], ai: [] };
    globalThis.restoreApiFetch = () => { apiFetch = realFetch; };
    const quote = { available: true, quote_id: crypto.randomUUID(), requests: 1, total_requests: 1, remaining: 9 };
    const answers = {
      credit_summary: () => ({
        ai_enabled: true, enrichment_enabled: true, ai_available: true, enrichment_available: true,
        can_manage: true, monthly_limit: 10, operator_limit: 10, history: [...jobs.intel, ...jobs.ai]
      }),
      intelligence_get: () => ({ profile: {}, signals: [], score: null, watching: false, jobs: jobs.intel }),
      intelligence_quote: () => quote,
      ai_quote: () => quote,
      ai_list: () => ({ items: jobs.ai }),
      intelligence_run: args => {
        jobs.intel = [{ id: 'intel-job', action: args.action, status: 'queued', contact_id: args.contact_id, created_at: new Date().toISOString() }];
        return { status: 'queued' };
      },
      ai_run: args => {
        jobs.ai = [{ id: 'ai-job', action: args.action, status: 'queued', objective: args.objective, created_at: new Date().toISOString() }];
        return { status: 'queued' };
      }
    };
    apiFetch = async (path, body, useKey) => {
      const answer = path === '/api/command' && answers[body?.name];
      return answer ? answer(body.arguments) : realFetch(path, body, useKey);
    };
    openIntelligence(${JSON.stringify(contactId)}, { tab: 'contact' });
  })()`);

  // Checked in the page at the moment the preview closes, before background polling can repaint it.
  const runAndReadControls = (box, run, stop) => browser.eval(`new Promise((resolve, reject) => {
    const deadline = Date.now() + 3000;
    document.querySelector('[data-intel-action="${run}"]').click();
    const check = () => {
      if (!document.querySelector('[data-intel-quote-box="${box}"]')) {
        const buttons = [...document.querySelectorAll('[data-intel-action="${stop}"]')];
        const save = document.querySelector('[data-intel-action="settings-save"]');
        resolve({
          count: buttons.length,
          disabled: buttons.filter(button => button.disabled).length,
          saveDisabled: save.disabled,
          saveText: save.textContent
        });
      } else if (Date.now() > deadline) reject(new Error('${run} did not finish'));
      else setTimeout(check, 5);
    };
    check();
  })`);
  const ready = { count: 2, disabled: 0, saveDisabled: false, saveText: 'Save settings' };

  await browser.click('[data-intel-action="intel-quote"]');
  await browser.click('#intelConsentEnrich');
  assert.deepEqual(
    await runAndReadControls('intelligence', 'intel-run', 'intel-stop'), ready,
    'Stop and Save settings are usable as soon as an enrichment request is saved'
  );

  await browser.click('#intel-tab-ai');
  await browser.type('#intelAiObjective', 'Summarize this fictional contact');
  await browser.click('[data-intel-action="ai-quote"]');
  await browser.click('#intelConsentAi');
  assert.deepEqual(
    await runAndReadControls('ai', 'ai-run', 'ai-cancel'), ready,
    'Cancel and Save settings are usable as soon as an AI request is saved'
  );

  await browser.eval('(() => { restoreApiFetch(); closeDialog(); })()');
  await browser.waitFor('!document.getElementById("pop").open', 'Intelligence dialog closed');
}

async function run() {
  if (process.env.COMET_OVERSIGHT_TEST === '1') return verifyOutreach();
  const fx = await seedRichWorkspace();
  const browser = await launchChrome();

  try {
    // 1. Verify login validation, agent token 403 rejection, and empty workspace empty states!
    await browser.setViewport(1280, 860, false);
    await browser.goto(ORIGIN + '/');
    await browser.waitFor('!document.getElementById("entry").hidden', 'login screen visible');
    const loginText = await browser.eval('document.getElementById("entry").innerText');
    assert.ok(loginText.includes('Simulation only'), 'Simulation status visible on login');
    assert.ok(await browser.eval('document.title.includes("Harksome")'), 'Login page title shows Harksome');
    assert.equal(
      await browser.eval('(() => { const img = document.querySelector("#entry img[src=\\"/brand/lockup.svg\\"][alt=\\"Harksome\\"]"); return !!img && img.complete && img.naturalWidth > 0; })()'),
      true,
      'Login screen renders Harksome lockup SVG'
    );

    // Agent token must be rejected cleanly on owner login (expected 403 network log)
    await browser.type('#token', AGENT);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('document.getElementById("accessError").textContent.includes("owner token")', 'agent token rejection message');
    browser.errors = browser.errors.filter(e => !e.includes('status of 403'));

    // Sign into empty workspace to verify ALL 6 empty states without errors
    await browser.type('#token', EMPTY_HUMAN);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('!document.getElementById("shell").hidden && document.querySelector("#main h1")?.textContent === "Inbox"', 'empty workspace Inbox');
    assert.ok((await browser.eval('document.body.innerText')).includes('caught up'), 'Empty Inbox state');
    for (const screen of ['People', 'Campaigns', 'Pipeline', 'Activity', 'Settings']) {
      await browser.click(`[data-do="nav:${screen}"]`);
      await browser.waitFor(`document.querySelector("#main h1")?.textContent === ${JSON.stringify(screen)}`, `empty ${screen}`);
    }
    // Sign out of empty workspace
    await browser.click('#accountBtn');
    await browser.click('[data-do="signOut"]');
    await browser.waitFor('!document.getElementById("entry").hidden', 'signed out back to login');

    // 2. Sign into populated workspace
    await browser.type('#token', HUMAN);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('!document.getElementById("shell").hidden && document.querySelector(".card.open")', 'populated Inbox with open review card');

    // Verify visible simulation status, Harksome lockup, and Public Sans font applied
    const fontCheck = await browser.eval('getComputedStyle(document.body).fontFamily');
    assert.ok(fontCheck.includes('Public Sans'), `Expected Public Sans, got ${fontCheck}`);
    assert.equal(
      await browser.eval('(() => { const img = document.querySelector("#side img[src=\\"/brand/lockup.svg\\"][alt=\\"Harksome\\"]"); return !!img && img.complete && img.naturalWidth > 0; })()'),
      true,
      'Sidebar renders Harksome lockup SVG'
    );
    const topSim = await browser.eval('document.querySelector(".top .sim")?.textContent || ""');
    assert.ok(topSim.includes('Simulation'), `Expected Simulation pill, got ${topSim}`);

    // Screenshot 1: Desktop Inbox (with proposed message beside customer words, goal, reason)
    await browser.screenshot('desktop-inbox.png');

    // Verify Inbox shows proposed message + customer words + goal + reason for review
    const inboxText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(inboxText.includes('What prompted this'), 'Inbox shows What prompted this');
    assert.ok(inboxText.includes('Help new teams get started'), 'Inbox shows Goal');
    assert.ok(inboxText.includes('Why you’re reviewing'), 'Inbox shows Why you are reviewing');

    // Test Back navigation + Escape: Inbox -> View contact -> Back to Inbox via Escape!
    await browser.click('.context [data-do^="goContact:"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "People" && document.querySelector(".top [data-do=\\"back\\"]")', 'drill-down to People with Back to Inbox');
    await browser.screenshot('desktop-people.png');
    const peopleText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(peopleText.includes('Where things stand'), 'People shows relationship summary');
    assert.ok(peopleText.includes('Consent'), 'People shows consent section');

    // Press Escape (with no dialog open) to navigate back to Inbox!
    await browser.eval('document.activeElement?.blur()');
    await browser.pressKey('Escape');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox"', 'Escape back navigation to Inbox');

    // Test Global Search (Ctrl+K) + ArrowDown + Enter!
    await browser.pressKey('k', 2); // Ctrl+K
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("globalSearch")', 'Ctrl+K search dialog');
    await browser.type('#globalSearch', 'Juniper Works onboarding');
    await browser.waitFor('document.querySelector("#searchResults")?.innerText.includes("Juniper Works onboarding")', 'search matched deal');
    await browser.pressKey('Enter');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Juniper Works onboarding"', 'Enter opened matched deal');
    await browser.screenshot('desktop-pipeline-detail.png');
    const dealDetailText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(dealDetailText.includes('Juniper Works') && dealDetailText.includes('Priya Shah') && dealDetailText.includes('Connected activity'), 'Deal detail connects company, people and activity');

    // Navigate back via click on Back button
    await browser.click('.top [data-do="back"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox"', 'Back button returned to Inbox');

    // Test Inbox actions + MCP parity:
    // (a) Approve Priya's one-off draft
    await browser.click(`[data-do="toggleCard:action:${fx.draftApprove.id}"]`);
    const isExpandedA = await browser.eval(`document.querySelector('[data-do="toggleCard:action:${fx.draftApprove.id}"]')?.getAttribute('aria-expanded')`);
    if (isExpandedA !== 'true') await browser.click(`[data-do="toggleCard:action:${fx.draftApprove.id}"]`);
    await browser.click(`[data-do="approveAction:${fx.draftApprove.id}"]`);
    await browser.waitFor(`!document.querySelector('[data-do="approveAction:${fx.draftApprove.id}"]')`, 'approved draft left pending queue');
    assert.equal((await mcp('message_status', { id: fx.draftApprove.id })).status, 'simulated', 'MCP sees approved message as simulated');

    // (b) Decline Jamie's draft
    const isExpandedB = await browser.eval(`document.querySelector('[data-do="toggleCard:action:${fx.draftDecline.id}"]')?.getAttribute('aria-expanded')`);
    if (isExpandedB !== 'true') await browser.click(`[data-do="toggleCard:action:${fx.draftDecline.id}"]`);
    await browser.click(`[data-do="declineAction:${fx.draftDecline.id}"]`);
    await browser.waitFor(`!document.querySelector('[data-do="declineAction:${fx.draftDecline.id}"]')`, 'declined draft left pending queue');
    assert.equal((await mcp('message_status', { id: fx.draftDecline.id })).status, 'rejected', 'MCP sees declined message as rejected');

    // (c) Request changes (revision) on Sam's outreach plan!
    const isExpandedP = await browser.eval(`document.querySelector('[data-do="toggleCard:plan:${fx.plan.id}"]')?.getAttribute('aria-expanded')`);
    if (isExpandedP !== 'true') await browser.click(`[data-do="toggleCard:plan:${fx.plan.id}"]`);
    await browser.click(`[data-do="revisePlan:${fx.plan.id}:${fx.plan.version}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("revisionForm")', 'revision dialog open');
    await browser.type('#revisionForm textarea[name="feedback"]', 'Suggest 11 a.m. instead of 10 a.m.');
    await browser.click('#revisionForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="revisePlan:${fx.plan.id}:${fx.plan.version}"]')`, 'plan revision submitted');
    assert.equal((await mcp('plan_get', { id: fx.plan.id })).approval, 'rejected', 'MCP sees revised plan as rejected');

    // (d) Approve newsletter edition via confirmation dialog!
    const isExpandedE = await browser.eval(`document.querySelector('[data-do="toggleCard:edition:${fx.edition.id}"]')?.getAttribute('aria-expanded')`);
    if (isExpandedE !== 'true') await browser.click(`[data-do="toggleCard:edition:${fx.edition.id}"]`);
    await browser.click(`[data-do="approveEdition:${fx.edition.id}"]`);
    await browser.waitFor(`document.getElementById("pop").open && !!document.querySelector('[data-do="confirmEdition:${fx.edition.id}"]')`, 'edition approval confirmation modal');
    await browser.click(`[data-do="confirmEdition:${fx.edition.id}"]`);
    await browser.waitFor('document.getElementById("main").innerText.includes("caught up")', 'all pending Inbox items resolved');
    const edStatus = await mcp('newsletter_status', { id: fx.edition.id });
    assert.equal(edStatus.simulated, 2, 'MCP sees both edition subscribers simulated');
    assert.equal(edStatus.pending, 0, 'MCP sees zero pending edition subscribers');

    // 3. Campaigns screen: audience, individual schedules, exceptions, owner pause, newsletters tab
    await browser.click('[data-do="nav:Campaigns"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Campaigns"', 'Campaigns screen');
    await browser.screenshot('desktop-campaigns.png');
    const campText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(campText.includes('Spring onboarding cohort'), 'Campaigns shows audience');
    assert.ok(campText.includes('Exceptions'), 'Campaigns shows exceptions');
    assert.ok(campText.includes('Avery Brooks') && campText.includes('suppressed'), 'Campaigns flags suppressed audience member exception');
    assert.ok(campText.includes('Individual schedules'), 'Campaigns shows individual schedules');

    // Pause campaign from UI -> confirm MCP sees owner_hold: true!
    await browser.click(`[data-do="campaignStatus:${fx.campaign.id}:paused"]`);
    await browser.waitFor('document.getElementById("main").innerText.includes("Owner pause active")', 'Owner pause banner visible');
    const campMcp = await mcp('campaign_get', { id: fx.campaign.id });
    assert.equal(campMcp.status, 'paused');
    assert.equal(campMcp.owner_hold, true, 'MCP confirms owner_hold set by console pause');

    // Inspect Newsletter editions tab
    await browser.click('[data-do="campTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("A shorter handoff between teammates")', 'Newsletter editions tab shows edition');

    // 4. Pipeline screen: Deals table + stage filter
    await browser.click('[data-do="nav:Pipeline"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Pipeline"', 'Pipeline screen');
    await browser.screenshot('desktop-pipeline.png');
    const pipeText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(pipeText.includes('Juniper Works onboarding') && pipeText.includes('Atlas Grove team plan'), 'Pipeline lists deals');

    // 5. Activity screen: evidence explanation & modal
    await browser.click('[data-do="nav:Activity"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Activity"', 'Activity screen');
    await browser.screenshot('desktop-activity.png');
    await browser.click('.events [data-do^="eventDetail:"]');
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Raw event record")', 'Activity evidence modal');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Activity modal closed');

    // 6. Settings screen: External clients (Access vs Availability), Grants, Accounts & Unipile, Goals
    await browser.click('[data-do="nav:Settings"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Settings"', 'Settings screen');
    await browser.screenshot('desktop-settings.png');
    await browser.click('[data-do="helpdesk"]');
    await browser.waitFor('!!document.querySelector("#supportForm")', 'Open private support form');
    await browser.type('#supportForm textarea','Please explain the One Company preview.');
    await browser.click('#supportForm button[type="submit"]');
    await browser.waitFor('document.querySelector("#supportList")?.innerText.includes("Please explain the One Company preview.")','Persisted support request');
    await browser.click('#pop [data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open','Closed help');
    await browser.click('[data-do="helpdesk"]');
    await browser.waitFor('document.querySelector("#supportList")?.innerText.includes("Waiting for a reply")','Support history in the current workspace');
    await browser.click('#pop [data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open','Closed support history');
    const setText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(setText.includes('ACCESS · HARKSOME POLICY') && setText.includes('AVAILABILITY · EXTERNAL RUNNER'), 'Settings distinguishes access from availability');
    assert.ok(setText.includes('Not hosted by Harksome'), 'Settings clarifies agent availability is external');
    assert.ok(setText.includes('Outreach autonomy') && setText.includes('Review') && setText.includes('Campaign') && setText.includes('Autonomous'), 'Settings shows Review / Campaign / Autonomous selector');
    assert.ok(setText.includes('External delivery is disabled') && setText.includes('Human LinkedIn approval'), 'Settings warns about disabled delivery and distinguishes human LinkedIn approval');
    assert.ok(setText.includes('Block all messaging'), 'Settings preserves independent blocked control');
    assert.ok(setText.includes('Delegated administration grants'), 'Settings manages delegation grants');

    // Grant delegation in Settings UI -> verify MCP identity.administers reflects it!
    if (SECOND_AGENT) {
      const grantToggle = await browser.eval('document.querySelector(\'[data-do^="toggleGrant:"]\')?.getAttribute("data-do")');
      if (grantToggle) {
        await browser.click(`[data-do="${grantToggle}"]`);
        await browser.waitFor(`document.querySelector('[data-do^="toggleGrant:"]')?.getAttribute('aria-checked') === 'true'`, 'grant switch toggled on');
        const idAfter = await mcp('identity');
        assert.equal(idAfter.administers.length, 1, 'MCP identity confirms delegation grant from Settings');
      }
    }

    // Accounts & Unipile tab
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Unipile LinkedIn")', 'Settings Accounts & Unipile tab');
    await browser.screenshot('desktop-settings-unipile.png');
    const uniText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(uniText.includes('env:UNIPILE_TEST_KEY') && uniText.includes('Disabled'), 'Unipile account shown disabled with env var ref');

    // 7. Phone layout (390x844): mobile review, bottom nav, More modal, zero horizontal overflow!
    // Create one fresh pending draft so mobile review card is open and testable
    const priyaFresh = (await mcp('contact_context', { id: fx.priya.id })).contact;
    await mcpMutate('message_send', {
      contact_id: priyaFresh.id, version: priyaFresh.version,
      subject: 'Mobile review follow-up',
      body: 'Hi Priya,\n\nChecking if Monday morning still works to share the onboarding plan.\n\nBest,\nOwner'
    });

    await browser.setViewport(390, 844, true);
    await browser.click('[data-do="nav:Inbox"]');
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.querySelector(".card.open") && document.getElementById("main").innerText.includes("Mobile review follow-up")', 'mobile Inbox review card open');
    await browser.screenshot('mobile-inbox.png');

    // Verify phone nav, mobile simulation badge, touch button height >= 44px, and zero horizontal overflow!
    const mobileMetrics = await browser.eval(`(() => {
      const approveBtn = document.querySelector('.card.open .ft .btn.pri');
      const phoneNav = document.getElementById('phone');
      const simBadge = document.querySelector('.top .sim');
      return {
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
        approveHeight: approveBtn ? approveBtn.getBoundingClientRect().height : 0,
        phoneVisible: phoneNav && getComputedStyle(phoneNav).display !== 'none',
        simVisible: simBadge && getComputedStyle(simBadge).display !== 'none' && simBadge.innerText.includes('Simulation')
      };
    })()`);
    assert.equal(mobileMetrics.overflow, false, 'Mobile Inbox has zero horizontal overflow');
    assert.ok(mobileMetrics.approveHeight >= 44, `Mobile approve button height ${mobileMetrics.approveHeight} < 44px`);
    assert.equal(mobileMetrics.phoneVisible, true, 'Mobile bottom nav is visible');
    assert.equal(mobileMetrics.simVisible, true, 'Mobile simulation status is visible');

    // Mobile People list -> profile -> All people back navigation
    await browser.click('#phone [data-do="nav:People"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "People"', 'mobile People list');
    await browser.click('[data-do^="selectPerson:"]');
    await browser.waitFor('!!document.querySelector("[data-do=\\"peopleBack\\"]")', 'mobile People profile with All people back');
    await browser.screenshot('mobile-people.png');
    await browser.click('[data-do="peopleBack"]');
    await browser.waitFor('!document.querySelector(".directory")?.classList.contains("viewing")', 'mobile People returned to list');

    // Mobile More menu -> Settings + zero overflow across all remaining screens
    for (const [step, target] of [
      ['#phone [data-do="nav:Campaigns"]', 'Campaigns'],
      ['#phone [data-do="nav:Pipeline"]', 'Pipeline'],
      ['#phone [data-do="more"]', 'More']
    ]) {
      await browser.click(step);
      if (target === 'More') {
        await browser.waitFor('document.getElementById("pop").open', 'mobile More modal');
        await browser.click('#pop [data-do="nav:Settings"]');
        await browser.waitFor('document.querySelector("#main h1")?.textContent === "Settings"', 'mobile Settings via More');
      } else {
        await browser.waitFor(`document.querySelector("#main h1")?.textContent === ${JSON.stringify(target)}`, `mobile ${target}`);
      }
      const overflow = await browser.eval('document.documentElement.scrollWidth > document.documentElement.clientWidth');
      assert.equal(overflow, false, `Mobile ${target} has zero horizontal overflow`);
    }

    // 8. Regression test: editing records and audiences preserves unloaded links past console bounds (>500 contacts, >200 records)!
    await browser.setViewport(1280, 860, false);
    const oldContact = await mcpMutate('contact_create', {
      name: 'Old Unloaded Contact',
      email: 'old-' + uid().slice(0, 6) + '@archive.invalid',
      company: 'Archive Co'
    });
    const oldCompany = await mcpMutate('record_save', {
      kind: 'company',
      title: 'Old Unloaded Company',
      stage: 'Archive'
    });
    // Push oldContact past the 500-contact console slice and oldCompany past the 200-record console slice.
    for (let batch = 0; batch < 50; batch++) {
      await Promise.all(Array.from({ length: 10 }, (_, j) =>
        mcpMutate('contact_create', {
          name: `Filler Contact ${batch * 10 + j}`,
          email: `filler-${batch}-${j}-${uid().slice(0, 6)}@example.invalid`,
          company: 'Filler Inc'
        })
      ));
    }
    for (let batch = 0; batch < 20; batch++) {
      await Promise.all(Array.from({ length: 10 }, (_, j) =>
        mcpMutate('record_save', {
          kind: 'task',
          title: `Filler Task ${batch * 10 + j}`
        })
      ));
    }
    // Touch Priya and Jamie so both are inside the top 500 loaded contacts while oldContact stays evicted.
    const priyaNow = (await mcp('contact_context', { id: fx.priya.id })).contact;
    const jamieNow = (await mcp('contact_context', { id: fx.jamie.id })).contact;
    await ownerCmd('contact_update', { id: priyaNow.id, version: priyaNow.version, notes: priyaNow.notes + ' (active)' });
    await ownerCmd('contact_update', { id: jamieNow.id, version: jamieNow.version, notes: jamieNow.notes + ' (active)' });

    const boundedDeal = await mcpMutate('record_save', {
      kind: 'deal',
      title: 'Bounded Link Deal',
      stage: 'Discovery',
      notes: 'Keep unloaded parent and contact intact.',
      parent_id: oldCompany.id,
      contact_ids: [oldContact.id, fx.priya.id],
      properties: { tier: 'enterprise', seats: 50 }
    });
    const boundedAudience = await mcpMutate('audience_save', {
      name: 'Bounded Cohort',
      contact_ids: [oldContact.id, fx.priya.id]
    });
    const boundedSender = await ownerCmd('sender_save', {
      name: 'Bounded Desk',
      channel: 'email',
      address: 'bounded-desk-' + uid().slice(0, 6) + '@comet.invalid'
    });
    const boundedCampaign = await mcpMutate('campaign_save', {
      name: 'Bounded Outreach',
      audience_id: boundedAudience.id,
      brief: 'Follow up with older contacts beyond the 500-contact directory cap.',
      status: 'active'
    });
    const oldContactPlan = await mcpMutate('plan_save', {
      campaign_id: boundedCampaign.id,
      contact_id: oldContact.id,
      contact_version: oldContact.version,
      touches: [{
        channel: 'email',
        sender_id: boundedSender.id,
        subject: 'Checking in beyond 500 cap',
        body: 'Hi Old Unloaded Contact, following up as discussed.',
        due_at: '2031-03-04T15:00:00Z'
      }]
    });
    const oldContactDraft = await mcpMutate('message_send', {
      contact_id: oldContact.id,
      version: oldContact.version,
      subject: 'Direct note beyond 500 cap',
      body: 'Hi Old Unloaded Contact, quick follow-up.'
    });

    // Confirm real server state genuinely excludes oldContact (>500) and oldCompany (>200).
    const stateResp = await fetch(ORIGIN + '/api/console/state', {
      headers: { Authorization: 'Bearer ' + HUMAN }
    });
    const boundedState = await stateResp.json();
    assert.ok(!boundedState.contacts.some(c => c.id === oldContact.id), 'oldContact must be outside loaded 500 contacts');
    assert.ok(!boundedState.records.some(r => r.id === oldCompany.id), 'oldCompany must be outside loaded 200 records');
    assert.ok(boundedState.contacts.some(c => c.id === fx.priya.id), 'Priya must be inside loaded 500 contacts');
    assert.ok(boundedState.records.some(r => r.id === boundedDeal.id), 'boundedDeal must be inside loaded 200 records');

    // Refresh browser console and verify plan & one-off approval WORK for oldContact (outside loaded 500)!
    await browser.click('[data-do="nav:Inbox"]');
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor(`!!document.querySelector('[data-do="toggleCard:plan:${oldContactPlan.id}"]')`, 'oldContact plan visible in Inbox');
    const isOldPlanExpanded = await browser.eval(`document.querySelector('[data-do="toggleCard:plan:${oldContactPlan.id}"]')?.getAttribute('aria-expanded')`);
    if (isOldPlanExpanded !== 'true') await browser.click(`[data-do="toggleCard:plan:${oldContactPlan.id}"]`);
    const oldPlanCardText = await browser.eval('document.querySelector(".card.open")?.innerText || ""');
    assert.ok(oldPlanCardText.includes('Old Unloaded Contact'), 'Inbox plan card shows real name for contact outside 500');
    const oldPlanApproveDisabled = await browser.eval(`document.querySelector('[data-do="approvePlan:${oldContactPlan.id}:${oldContactPlan.version}"]')?.disabled`);
    assert.equal(oldPlanApproveDisabled, false, 'Approve plan must be enabled for contact outside loaded 500');

    // Click View contact on the beyond-500 person -> verifies on-demand /api/console/contact/{id} fetch works!
    await browser.click('.card.open .context [data-do^="goContact:"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "People" && document.getElementById("main").innerText.includes("Old Unloaded Contact")', 'on-demand contact profile loaded for person outside 500');
    await browser.click('.top [data-do="back"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox"', 'returned to Inbox from beyond-500 contact');

    // Approve the plan for the person outside the loaded 500 -> verify MCP plan_get confirms approved!
    const isOldPlanStillOpen = await browser.eval(`document.querySelector('[data-do="toggleCard:plan:${oldContactPlan.id}"]')?.getAttribute('aria-expanded')`);
    if (isOldPlanStillOpen !== 'true') await browser.click(`[data-do="toggleCard:plan:${oldContactPlan.id}"]`);
    await browser.click(`[data-do="approvePlan:${oldContactPlan.id}:${oldContactPlan.version}"]`);
    await browser.waitFor(`!document.querySelector('[data-do="approvePlan:${oldContactPlan.id}:${oldContactPlan.version}"]')`, 'oldContact plan approved from Inbox');
    assert.equal((await mcp('plan_get', { id: oldContactPlan.id })).approval, 'approved', 'MCP confirms plan approved for contact outside loaded 500');

    // Approve the one-off draft for the person outside the loaded 500 -> verify MCP message_status confirms simulated!
    const isOldDraftOpen = await browser.eval(`document.querySelector('[data-do="toggleCard:action:${oldContactDraft.id}"]')?.getAttribute('aria-expanded')`);
    if (isOldDraftOpen !== 'true') await browser.click(`[data-do="toggleCard:action:${oldContactDraft.id}"]`);
    const oldDraftApproveDisabled = await browser.eval(`document.querySelector('[data-do="approveAction:${oldContactDraft.id}"]')?.disabled`);
    assert.equal(oldDraftApproveDisabled, false, 'Approve action must be enabled for contact outside loaded 500');
    await browser.click(`[data-do="approveAction:${oldContactDraft.id}"]`);
    await browser.waitFor(`!document.querySelector('[data-do="approveAction:${oldContactDraft.id}"]')`, 'oldContact draft approved from Inbox');
    assert.equal((await mcp('message_status', { id: oldContactDraft.id })).status, 'simulated', 'MCP confirms one-off draft approved for contact outside loaded 500');

    // Now open Bounded Link Deal in Pipeline
    await browser.click('[data-do="nav:Pipeline"]');
    await browser.waitFor(`!!document.querySelector('[data-do="openRecord:${boundedDeal.id}"]')`, 'Bounded Link Deal listed in Pipeline');
    await browser.click(`[data-do="openRecord:${boundedDeal.id}"]`);
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Bounded Link Deal"', 'Bounded Link Deal detail open');

    const boundedDetailText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(boundedDetailText.includes('Old Unloaded Company') && boundedDetailText.includes(oldCompany.id), 'Detail shows unloaded parent title and ID');
    assert.ok(boundedDetailText.includes('Connected people (2)') && boundedDetailText.includes('Old Unloaded Contact'), 'Detail shows connected people count including beyond-500 contact');

    // Edit ONLY stage (unrelated edit) -> verify parent_id, unloaded contact, loaded contact, and properties all survive!
    await browser.click(`[data-do="editRecord:${boundedDeal.id}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("recordForm")', 'record edit modal open');
    const recordFormText = await browser.eval('document.getElementById("recordForm").innerText');
    assert.ok(recordFormText.includes('outside the loaded 500 will be preserved'), 'Record form notifies about preserved unloaded contact');
    assert.equal(await browser.eval(`!!document.querySelector('#recordForm input[name="contacts"][value="${oldContact.id}"]')`), false, 'oldContact has no checkbox in recordForm');
    await browser.type('#recordForm input[name="stage"]', 'Negotiation');
    await browser.click('#recordForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Negotiation")', 'record stage saved');

    const dealAfterStage = await mcp('record_get', { id: boundedDeal.id });
    assert.equal(dealAfterStage.record.stage, 'Negotiation');
    assert.equal(dealAfterStage.record.parent_id, oldCompany.id, 'Unloaded parent_id preserved on unrelated record edit');
    assert.deepEqual([...dealAfterStage.record.contact_ids].sort(), [oldContact.id, fx.priya.id].sort(), 'Unloaded contact_id preserved on unrelated record edit');
    assert.deepEqual(dealAfterStage.record.properties, { tier: 'enterprise', seats: 50 }, 'Properties preserved on unrelated record edit');

    // Now ALSO add a loaded contact (Jamie) while oldContact is still unloaded -> verify oldContact is STILL preserved!
    await browser.click(`[data-do="editRecord:${boundedDeal.id}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("recordForm")', 'record edit modal reopened');
    await browser.eval(`(() => {
      const cb = document.querySelector('#recordForm input[name="contacts"][value="${fx.jamie.id}"]');
      if (!cb) throw new Error('Jamie checkbox missing');
      cb.checked = true;
    })()`);
    await browser.click('#recordForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Connected people (3)")', 'record contacts updated with unloaded preserved');

    const dealAfterContacts = await mcp('record_get', { id: boundedDeal.id });
    assert.equal(dealAfterContacts.record.parent_id, oldCompany.id, 'Unloaded parent_id still preserved after contact edit');
    assert.deepEqual([...dealAfterContacts.record.contact_ids].sort(), [oldContact.id, fx.priya.id, fx.jamie.id].sort(), 'Unloaded contact preserved when adding a loaded contact');

    // Verify incomplete-write rejection guard: if existing parent option is absent from DOM, save is refused without losing parent_id!
    await browser.click(`[data-do="editRecord:${boundedDeal.id}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("recordForm")', 'record edit modal opened for incomplete-write check');
    await browser.eval(`(() => {
      const sel = document.querySelector('#recordForm select[name="parent_id"]');
      for (const opt of [...sel.options]) {
        if (opt.value === ${JSON.stringify(oldCompany.id)}) opt.remove();
      }
      sel.value = '';
    })()`);
    await browser.type('#recordForm input[name="stage"]', 'Should not overwrite');
    await browser.click('#recordForm button[type="submit"]');
    await browser.waitFor('document.getElementById("formError")?.textContent.includes("Existing parent link is missing")', 'incomplete parent write rejected');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'closed rejected record modal');
    const dealAfterRejected = await mcp('record_get', { id: boundedDeal.id });
    assert.equal(dealAfterRejected.record.stage, 'Negotiation', 'Rejected incomplete write did not modify stage');
    assert.equal(dealAfterRejected.record.parent_id, oldCompany.id, 'Rejected incomplete write preserved parent_id');

    // Also verify Audience edit preserves unloaded members on unrelated rename AND when adding a loaded member!
    await browser.click('[data-do="nav:Campaigns"]');
    await browser.click('[data-do="campTab:2"]');
    await browser.waitFor(`!!document.querySelector('[data-do="editAudience:${boundedAudience.id}"]')`, 'Bounded Cohort visible in Audiences');
    await browser.click(`[data-do="editAudience:${boundedAudience.id}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("audienceForm")', 'audience edit modal open');
    const audFormText = await browser.eval('document.getElementById("audienceForm").innerText');
    assert.ok(audFormText.includes('outside the loaded 500 contacts will be preserved'), 'Audience form notifies about preserved unloaded member');
    assert.equal(await browser.eval(`!!document.querySelector('#audienceForm input[name="contacts"][value="${oldContact.id}"]')`), false, 'oldContact has no checkbox in audienceForm');
    await browser.type('#audienceForm input[name="name"]', 'Bounded Cohort Renamed');
    await browser.click('#audienceForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Bounded Cohort Renamed")', 'audience rename saved');

    const audAfterRename = await mcp('audience_get', { id: boundedAudience.id });
    assert.equal(audAfterRename.name, 'Bounded Cohort Renamed');
    assert.deepEqual([...audAfterRename.contact_ids].sort(), [oldContact.id, fx.priya.id].sort(), 'Unloaded audience member preserved on rename');

    await browser.click(`[data-do="editAudience:${boundedAudience.id}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("audienceForm")', 'audience edit modal reopened');
    await browser.eval(`(() => {
      const cb = document.querySelector('#audienceForm input[name="contacts"][value="${fx.jamie.id}"]');
      if (!cb) throw new Error('Jamie audience checkbox missing');
      cb.checked = true;
    })()`);
    await browser.click('#audienceForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("3 active contacts")', 'audience member added with unloaded preserved');

    const audAfterAdd = await mcp('audience_get', { id: boundedAudience.id });
    assert.deepEqual([...audAfterAdd.contact_ids].sort(), [oldContact.id, fx.priya.id, fx.jamie.id].sort(), 'Unloaded audience member preserved when adding a loaded contact');

    await verifyIntelligenceControls(browser, fx.priya.id);

    assert.deepEqual(browser.errors, [], `Uncaught browser errors: ${browser.errors.join('; ')}`);
    console.log('ALL E2E CHECKS PASSED (desktop + phone + keyboard + search + back nav + empty states + bounded unloaded-link preservation + MCP parity)');
  } finally {
    await browser.close();
  }
}

run().catch(err => {
  console.error('E2E FAILED:', err);
  process.exit(1);
});
