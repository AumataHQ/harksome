#!/usr/bin/env node
/**
 * Focused headless Chrome E2E verification for Comet owner outreach oversight UI:
 * - Serves real web/index.html, web/app.js, web/app.css over 127.0.0.1 loopback with strict CSP.
 * - Uses fictional fixtures only; prospect outreach remains OFF; zero external network calls.
 * - Verifies:
 *   1. Feature omitted completely when S.outreach is absent.
 *   2. Prominent paused state + preserved owner test route when S.outreach is present & off.
 *   3. Settings -> Outreach authority: readiness grid, existing agents/senders, grant review/create/
 *      edit/revoke (grant_save, grant_revoke) + server-side error handling + manual LinkedIn draft.
 *   4. Inbox -> newsletter_authorize (subject, topic, body, exact recipient count, date, delivery
 *      status, explicit confirmation checkbox).
 *   5. Inbox -> manual LinkedIn invitation handoff (linkedin_invitation_record mark sent / cancel,
 *      safe profile link, copy link/draft, local draft edit, XSS URL refusal, NEVER auto-send).
 *   6. Secret non-exposure, keyboard support (Escape back & dialog close), and 390x844 mobile layout.
 */

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { serveBrandAsset } from './brand_assets.mjs';

const __dirname = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(__dirname, '..');
const WEB_DIR = join(REPO_ROOT, 'web');
const CHROME_BIN = process.env.CHROME_BIN || 'google-chrome';
const SHOTS_DIR = process.env.COMET_SHOTS_DIR || '';

const INDEX_HTML = readFileSync(join(WEB_DIR, 'index.html'), 'utf8');
const APP_JS = readFileSync(join(WEB_DIR, 'app.js'), 'utf8');
const APP_CSS = readFileSync(join(WEB_DIR, 'app.css'), 'utf8');

const TOKEN = 'fictional-owner-token-oversight-test';
const CANARY_SECRET = 'sk_live_fictional_canary_never_expose_987654';
const CSP_HEADER =
  "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; manifest-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";

const sleep = ms => new Promise(r => setTimeout(r, ms));
const uid = () => crypto.randomUUID();

function createFixtureStore() {
  const now = new Date().toISOString();
  const ids = {
    ws: '11111111-1111-4111-8111-111111111111',
    owner: '22222222-2222-4222-8222-222222222222',
    agentCodex: '33333333-3333-4333-8333-333333333331',
    agentHelper: '33333333-3333-4333-8333-333333333332',
    contactPriya: '44444444-4444-4444-8444-444444444441',
    contactSam: '44444444-4444-4444-8444-444444444442',
    senderLiveEmail: '55555555-5555-4555-8555-555555555551',
    senderLinkedin: '55555555-5555-4555-8555-555555555552',
    campaignOnboarding: '56666666-6666-4666-8666-666666666661',
    campaignFollowup: '56666666-6666-4666-8666-666666666662',
    audiencePilot: '57777777-7777-4777-8777-777777777771',
    audienceSecond: '57777777-7777-4777-8777-777777777772',
    grantActive: '66666666-6666-4666-8666-666666666661',
    grantRevoked: '66666666-6666-4666-8666-666666666662',
    editionPending: '77777777-7777-4777-8777-777777777771',
    editionReject: '77777777-7777-4777-8777-777777777773',
    editionDone: '77777777-7777-4777-8777-777777777772',
    inviteValid: '88888888-8888-4888-8888-888888888881',
    inviteUnsafe: '88888888-8888-4888-8888-888888888882',
    goalCodex: '99999999-9999-4999-8999-999999999991'
  };
  const EDITION_SHA256 = 'a3f1c9e2b4d607891234567890abcdefa3f1c9e2b4d607891234567890abcdef';
  const EDITION_REJECT_SHA256 = 'c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4';

  const baseState = {
    workspace_id: ids.ws,
    workspace: 'Fictional Oversight Desk',
    actor_id: ids.owner,
    actor: 'Owner',
    simulation: {
      unipile_v2: true,
      mode: 'restricted',
      external_delivery: true,
      live_senders: 1,
      reply_ingestion: 'connected',
      worker_dispatch: 'ready'
    },
    contacts: [
      {
        id: ids.contactPriya,
        name: 'Priya Shah',
        email: 'priya@juniper.invalid',
        company: 'Juniper Works',
        notes: 'Requested a product walkthrough next week.',
        version: 2,
        suppressed: false,
        updated_at: now,
        topics: ['product notes'],
        subscriptions: [
          { topic: 'product notes', subscribed: true, evidence: 'Fictional signup form', updated_at: now }
        ],
        addresses: { linkedin: 'priya-shah-fictional' }
      },
      {
        id: ids.contactSam,
        name: 'Sam Rivera',
        email: 'sam@northline.invalid',
        company: 'Northline IT',
        notes: 'Met at fictional demo day.',
        version: 1,
        suppressed: false,
        updated_at: now,
        topics: [],
        subscriptions: [],
        addresses: { linkedin: 'sam-rivera-fictional' }
      }
    ],
    records: [],
    goals: [
      {
        id: ids.goalCodex,
        actor_id: ids.agentCodex,
        agent: 'Codex',
        title: 'Coordinate fictional pilot onboarding',
        notes: 'Prepare drafts and handoffs for owner confirmation.',
        status: 'active',
        version: 1,
        updated_at: now
      }
    ],
    agents: [
      {
        id: ids.agentCodex,
        name: 'Codex',
        enabled: true,
        can_write: true,
        can_publish: true,
        send_mode: 'review',
        autonomy_mode: 'review',
        last_active_at: now,
        pending_wakeups: 0,
        due_wakeups: 0,
        administered_by: [],
        administers: [],
        availability: 'external'
      },
      {
        id: ids.agentHelper,
        name: 'Helper',
        enabled: false,
        can_write: false,
        can_publish: false,
        send_mode: 'deny',
        autonomy_mode: 'review',
        last_active_at: null,
        pending_wakeups: 0,
        due_wakeups: 0,
        administered_by: [],
        administers: [],
        availability: 'external'
      }
    ],
    senders: [
      {
        id: ids.senderLiveEmail,
        name: 'Owner Test Mail',
        channel: 'email',
        address: 'owner-test@comet.invalid',
        provider: 'unipile',
        credential_ref: 'env:UNIPILE_TEST',
        enabled: true,
        daily_limit: 20,
        version: 2,
        updated_at: now,
        availability: 'live',
        readiness: {
          connection_status: 'connected',
          account_ready: true,
          ready_for_delivery: true,
          credentials_configured: true,
          blockers: [],
          supported_actions: ['send_email'],
          unsupported_actions: [],
          limits: {}
        },
        unipile_account: {
          id: 'aaaa0000-0000-4000-8000-000000000001',
          provider_account_id: 'acc_test_1',
          provider_type: 'GOOGLE_OAUTH',
          status: 'ok',
          provider_status: 'OK',
          capabilities: { verified_identity: 'owner-test@comet.invalid', imported: true },
          last_error_code: null,
          last_error_detail: null,
          connected_at: now,
          reconnected_at: null,
          last_synced_at: now,
          disconnected_at: null
        },
        open_connect_sessions: 0
      },
      {
        id: ids.senderLinkedin,
        name: 'Founder LinkedIn',
        channel: 'linkedin',
        address: 'founder-fictional',
        provider: 'unipile',
        credential_ref: 'env:UNIPILE_LI',
        enabled: false,
        daily_limit: 15,
        version: 1,
        updated_at: now,
        availability: 'disabled',
        readiness: {
          connection_status: 'connected',
          account_ready: true,
          ready_for_delivery: false,
          credentials_configured: true,
          blockers: ['sender_disabled'],
          supported_actions: [],
          unsupported_actions: [],
          limits: {}
        },
        unipile_account: null,
        open_connect_sessions: 0
      }
    ],
    audiences: [],
    campaigns: [],
    plans: [],
    editions: [],
    actions: [],
    events: [],
    prompts: [
      {
        contact_id: ids.contactPriya,
        latest_reply: {
          id: 101,
          body: 'Happy to connect on LinkedIn ahead of Tuesday.',
          source: 'owner simulation',
          created_at: now
        },
        latest_memory: null
      }
    ],
    wakeups: [],
    delivery_issues: []
  };

  const outreachFixture = {
    prospects_enabled: false,
    autonomy_enabled: false,
    resend_ready: true,
    linkedin_authorized: true,
    // Intentionally attach canary secret fields to verify UI NEVER leaks arbitrary/secret keys.
    internal_secret_token: CANARY_SECRET,
    resend_api_key: CANARY_SECRET,
    resend_webhook_secret: CANARY_SECRET,
    campaigns: [
      { id: ids.campaignOnboarding, name: 'Q1 Pilot Onboarding', version: 2, audience_id: ids.audiencePilot },
      { id: ids.campaignFollowup, name: 'Q1 LinkedIn Follow-up', version: 1, audience_id: ids.audienceSecond }
    ],
    audiences: [
      { id: ids.audiencePilot, name: 'Fictional Pilot Cohort', version: 3 },
      { id: ids.audienceSecond, name: 'Fictional LinkedIn Cohort', version: 5 }
    ],
    grants: [
      {
        id: ids.grantActive,
        version: 1,
        agent_id: ids.agentCodex,
        campaign_id: ids.campaignOnboarding,
        audience_id: ids.audiencePilot,
        audience_version: 3,
        sender_id: ids.senderLiveEmail,
        channel: 'email',
        scope: 'campaign',
        status: 'active',
        max_new_contacts_per_day: 25,
        max_touches: 3,
        total_budget: 100,
        used_today: 0,
        granted_by: 'Owner',
        created_at: now,
        updated_at: now,
        expires_at: '2027-02-01T18:00:00Z',
        api_key: CANARY_SECRET
      },
      {
        id: ids.grantRevoked,
        version: 2,
        agent_id: ids.agentHelper,
        campaign_id: ids.campaignOnboarding,
        audience_id: ids.audiencePilot,
        audience_version: 3,
        sender_id: ids.senderLinkedin,
        channel: 'linkedin',
        scope: 'campaign',
        status: 'revoked',
        max_new_contacts_per_day: 10,
        max_touches: 2,
        total_budget: 40,
        granted_by: 'Owner',
        created_at: now,
        updated_at: now,
        expires_at: '2027-01-15T18:00:00Z',
        revoked_at: now,
        revoked_by: 'Owner',
        revoke_reason: 'Pilot paused'
      }
    ],
    editions: [
      {
        id: ids.editionPending,
        topic: 'product notes',
        subject: 'Winter launch checklist for teams',
        heading: 'Three onboarding updates for winter',
        preheader: 'Fictional release summary for opted-in teams',
        body_text: 'Hi there,\n\nHere are three fictional notes for your onboarding review.\n\nUnsubscribe anytime.',
        scheduled_at: '2026-12-29T15:00:00Z',
        recipient_count: 42,
        status: 'pending_authorization',
        content_sha256: EDITION_SHA256,
        secret_key: CANARY_SECRET
      },
      {
        id: ids.editionReject,
        topic: 'product notes',
        subject: 'Early draft to reject while Resend paused',
        heading: 'Draft heading',
        preheader: 'Fictional draft for rejection test',
        body_text: 'Draft text to be rejected while Resend is not ready.',
        scheduled_at: '2026-12-28T14:00:00Z',
        recipient_count: 15,
        status: 'pending_authorization',
        content_sha256: EDITION_REJECT_SHA256
      },
      {
        id: ids.editionDone,
        topic: 'product notes',
        subject: 'Autumn release summary',
        heading: 'Autumn highlights',
        preheader: 'Recap of autumn notes',
        body_text: 'Previously completed fictional edition.',
        scheduled_at: '2026-11-15T12:00:00Z',
        recipient_count: 19,
        status: 'completed',
        content_sha256: 'b4e2d0f1a2c345678901234567890abcdefb4e2d0f1a2c345678901234567890'
      }
    ],
    invitations: [
      {
        id: ids.inviteValid,
        version: 1,
        contact_id: ids.contactPriya,
        contact_name: 'Priya Shah',
        sender_id: ids.senderLinkedin,
        status: 'prepared',
        linkedin_url: 'https://www.linkedin.com/in/priya-shah-fictional',
        note_draft: 'Hi Priya — great hearing from you. Happy to connect here before Tuesday.',
        message_draft: 'Thanks for connecting, Priya — sharing the one-page onboarding note next.',
        reason: 'Requested connection ahead of onboarding walkthrough.',
        updated_at: now,
        cookie: CANARY_SECRET
      },
      {
        id: ids.inviteUnsafe,
        version: 2,
        contact_id: ids.contactSam,
        contact_name: 'Sam Rivera',
        sender_id: ids.senderLinkedin,
        status: 'prepared',
        linkedin_url: 'javascript:alert(1)',
        note_draft: 'Hi Sam — fictional unsafe URL test case.',
        message_draft: '',
        reason: 'Verify unsafe link schemes are never rendered.',
        updated_at: '2026-12-28T10:00:00Z'
      }
    ]
  };

  let includeOutreach = false;
  let failNextAgentSet = null;
  const commands = [];

  function currentState() {
    const cloned = structuredClone(baseState);
    if (includeOutreach) cloned.outreach = structuredClone(outreachFixture);
    return cloned;
  }

  function handleCommand(name, args, idempotencyKey) {
    commands.push({ name, arguments: args, idempotencyKey });
    if (name === 'unipile_account_list') {
      return { status: 200, body: { accounts: [] } };
    }
    if (name === 'agent_set') {
      if (failNextAgentSet) {
        const msg = failNextAgentSet;
        failNextAgentSet = null;
        return { status: 400, body: { error: msg } };
      }
      const allowed = new Set(['id', 'enabled', 'can_write', 'can_publish', 'send_mode', 'autonomy_mode']);
      for (const k of Object.keys(args)) {
        if (!allowed.has(k)) {
          return { status: 400, body: { error: `Unexpected agent_set key: ${k}` } };
        }
      }
      const ag = baseState.agents.find(x => x.id === args.id);
      if (!ag) return { status: 404, body: { error: 'Agent not found.' } };
      if (!['review', 'allow', 'deny'].includes(args.send_mode)) {
        return { status: 400, body: { error: 'Invalid send_mode.' } };
      }
      let nextAutonomy = ag.autonomy_mode || 'review';
      if (args.autonomy_mode !== undefined) {
        if (!['review', 'campaign', 'autonomous'].includes(args.autonomy_mode)) {
          return { status: 400, body: { error: 'Invalid autonomy_mode.' } };
        }
        const expectedSend = args.autonomy_mode === 'review' ? 'review' : 'allow';
        if (args.send_mode !== expectedSend) {
          return { status: 400, body: { error: `send_mode ${args.send_mode} conflicts with autonomy_mode ${args.autonomy_mode}.` } };
        }
        nextAutonomy = args.autonomy_mode;
      }
      ag.enabled = Boolean(args.enabled);
      ag.can_write = Boolean(args.can_write);
      if (args.can_publish !== undefined) ag.can_publish = Boolean(args.can_publish);
      ag.send_mode = args.send_mode;
      ag.autonomy_mode = nextAutonomy;
      return {
        status: 200,
        body: {
          id: ag.id,
          name: ag.name,
          enabled: ag.enabled,
          can_write: ag.can_write,
          can_publish: ag.can_publish,
          send_mode: ag.send_mode,
          autonomy_mode: ag.autonomy_mode
        }
      };
    }
    if (name === 'grant_save') {
      const keys = Object.keys(args).sort();
      if (args.id) {
        const expectedEdit = 'expires_at,id,max_new_contacts_per_day,max_touches,total_budget,version';
        if (keys.join(',') !== expectedEdit) {
          return { status: 400, body: { error: `Unexpected grant_save edit keys: ${keys.join(',')}` } };
        }
        const g = outreachFixture.grants.find(x => x.id === args.id);
        if (!g) return { status: 404, body: { error: 'Grant not found.' } };
        if (args.version !== g.version) return { status: 409, body: { error: 'Grant version mismatch.' } };
        Object.assign(g, {
          expires_at: args.expires_at,
          max_new_contacts_per_day: args.max_new_contacts_per_day,
          max_touches: args.max_touches,
          total_budget: args.total_budget,
          version: g.version + 1,
          updated_at: new Date().toISOString()
        });
        return { status: 200, body: { id: g.id, version: g.version } };
      }
      const expectedCampaign = 'agent_id,audience_version,campaign_id,channel,expires_at,max_new_contacts_per_day,max_touches,sender_id,total_budget';
      const expectedScoped = 'agent_id,audience_version,campaign_id,channel,expires_at,max_new_contacts_per_day,max_touches,scope,sender_id,total_budget';
      if (keys.join(',') !== expectedCampaign && keys.join(',') !== expectedScoped) {
        return { status: 400, body: { error: `Unexpected grant_save create keys: ${keys.join(',')}` } };
      }
      const scope = args.scope === undefined ? 'campaign' : String(args.scope);
      if (scope !== 'campaign' && scope !== 'standing') {
        return { status: 400, body: { error: 'Grant scope must be campaign or standing.' } };
      }
      if (args.channel !== 'email' && args.channel !== 'linkedin') {
        return { status: 400, body: { error: 'Channel must be email or linkedin.' } };
      }
      const ag = baseState.agents.find(x => x.id === args.agent_id);
      if (scope === 'standing') {
        if (!ag || !ag.enabled || ag.send_mode !== 'allow' || ag.autonomy_mode !== 'autonomous') {
          return { status: 400, body: { error: 'Standing grants require an enabled agent in autonomous mode.' } };
        }
        if (!args.campaign_id) {
          return { status: 400, body: { error: 'Standing grants still require an anchor campaign_id.' } };
        }
      }
      if (args.max_new_contacts_per_day === 999) {
        return { status: 400, body: { error: 'Server policy rejected daily cap 999.' } };
      }
      const camp = outreachFixture.campaigns.find(c => c.id === args.campaign_id);
      const created = {
        id: uid(),
        version: 1,
        agent_id: args.agent_id,
        campaign_id: args.campaign_id,
        audience_id: camp?.audience_id || null,
        audience_version: args.audience_version,
        sender_id: args.sender_id,
        channel: args.channel,
        scope,
        status: 'active',
        max_new_contacts_per_day: args.max_new_contacts_per_day,
        max_touches: args.max_touches,
        total_budget: args.total_budget,
        used_today: 0,
        granted_by: 'Owner',
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
        expires_at: args.expires_at
      };
      outreachFixture.grants.unshift(created);
      return { status: 200, body: { id: created.id, version: created.version, scope: created.scope } };
    }
    if (name === 'grant_revoke') {
      const keys = Object.keys(args).sort();
      if (keys.join(',') !== 'id,version') {
        return { status: 400, body: { error: `Unexpected grant_revoke keys: ${keys.join(',')}` } };
      }
      const g = outreachFixture.grants.find(x => x.id === args.id);
      if (!g) return { status: 404, body: { error: 'Grant not found.' } };
      if (args.version !== g.version) return { status: 409, body: { error: 'Grant version mismatch.' } };
      g.status = 'revoked';
      g.revoked_at = new Date().toISOString();
      g.revoked_by = 'Owner';
      g.version = (g.version || 1) + 1;
      return { status: 200, body: { id: g.id, status: g.status } };
    }
    if (name === 'newsletter_authorize') {
      const keys = Object.keys(args).sort();
      if (keys.join(',') !== 'approve,content_sha256,id') {
        return { status: 400, body: { error: `Unexpected newsletter_authorize keys: ${keys.join(',')}` } };
      }
      if (typeof args.approve !== 'boolean') {
        return { status: 400, body: { error: 'approve must be boolean.' } };
      }
      const ed = outreachFixture.editions.find(x => x.id === args.id);
      if (!ed) return { status: 404, body: { error: 'Edition not found.' } };
      if (args.content_sha256 !== ed.content_sha256) {
        return { status: 409, body: { error: 'Content digest mismatch; refresh and confirm again.' } };
      }
      ed.status = args.approve ? 'authorized' : 'cancelled';
      return { status: 200, body: { id: ed.id, status: ed.status } };
    }
    if (name === 'linkedin_invitation_record') {
      const keys = Object.keys(args).sort();
      if (keys.join(',') !== 'id,status,version') {
        return { status: 400, body: { error: `Unexpected linkedin_invitation_record keys: ${keys.join(',')}` } };
      }
      if (!['sent', 'cancelled'].includes(args.status)) {
        return { status: 400, body: { error: 'Invalid LinkedIn invitation status.' } };
      }
      const inv = outreachFixture.invitations.find(x => x.id === args.id);
      if (!inv) return { status: 404, body: { error: 'Invitation not found.' } };
      if (args.version !== inv.version) return { status: 409, body: { error: 'Invitation version mismatch.' } };
      inv.status = args.status;
      inv.version = (inv.version || 1) + 1;
      inv.updated_at = new Date().toISOString();
      return { status: 200, body: { id: inv.id, version: inv.version, status: inv.status } };
    }
    return { status: 400, body: { error: `Unknown command: ${name}` } };
  }

  return {
    ids,
    EDITION_SHA256,
    EDITION_REJECT_SHA256,
    commands,
    setIncludeOutreach: v => { includeOutreach = v; },
    setProspectsEnabled: v => { outreachFixture.prospects_enabled = v; },
    setAutonomyEnabled: v => { outreachFixture.autonomy_enabled = v; },
    setLinkedinAuthorized: v => { outreachFixture.linkedin_authorized = v; },
    setSimulationMode: (mode, externalDelivery, liveSenders) => {
      baseState.simulation.mode = mode;
      baseState.simulation.external_delivery = externalDelivery;
      baseState.simulation.live_senders = liveSenders;
    },
    setFailNextAgentSet: msg => { failNextAgentSet = msg; },
    setResendReady: v => { outreachFixture.resend_ready = v; },
    setLegacySesReady: v => {
      if (v === undefined) delete outreachFixture.ses_ready;
      else outreachFixture.ses_ready = v;
    },
    currentState,
    handleCommand
  };
}

const signIn = { enabled: true, email: '', code: '', loggedOut: false };

function startServer(store) {
  const server = createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const baseHeaders = {
      'Content-Security-Policy': CSP_HEADER,
      'Referrer-Policy': 'no-referrer',
      'Cache-Control': 'no-store',
      'X-Content-Type-Options': 'nosniff'
    };
    if (req.method === 'GET' && url.pathname === '/') {
      res.writeHead(200, { ...baseHeaders, 'Content-Type': 'text/html; charset=utf-8' });
      res.end(INDEX_HTML);
      return;
    }
    if (req.method === 'GET' && url.pathname === '/app.js') {
      res.writeHead(200, { ...baseHeaders, 'Content-Type': 'text/javascript; charset=utf-8' });
      res.end(APP_JS);
      return;
    }
    if (req.method === 'GET' && url.pathname === '/app.css') {
      res.writeHead(200, { ...baseHeaders, 'Content-Type': 'text/css; charset=utf-8' });
      res.end(APP_CSS);
      return;
    }
    if (req.method === 'GET' && serveBrandAsset(url.pathname, res, baseHeaders)) {
      return;
    }
    const signedIn = req.headers.cookie === '__Host-fixture=owner';
    if (req.method === 'GET' && url.pathname === '/auth/config') {
      res.writeHead(200, { ...baseHeaders, 'Content-Type': 'application/json' });
      return res.end(JSON.stringify({ enabled: signIn.enabled, signed_in: signedIn }));
    }
    if (req.method === 'POST' && url.pathname.startsWith('/auth/')) {
      assert.equal(req.headers.origin, 'http://' + req.headers.host);
      let body = '';
      req.on('data', chunk => { body += chunk; });
      req.on('end', () => {
        const input = JSON.parse(body || '{}');
        if (url.pathname === '/auth/request') {
          signIn.email = input.email;
          res.writeHead(202);
        } else if (url.pathname === '/auth/redeem') {
          signIn.code = input.code;
          res.writeHead(204, { 'Set-Cookie': '__Host-fixture=owner; HttpOnly; Secure; Path=/; SameSite=Lax' });
        } else if (url.pathname === '/auth/logout') {
          signIn.loggedOut = signedIn;
          res.writeHead(204, { 'Set-Cookie': '__Host-fixture=; Max-Age=0; Secure; Path=/' });
        } else res.writeHead(404);
        res.end();
      });
      return;
    }
    const browserSession = signedIn && req.headers['x-comet-console'] === '1' && !req.headers.authorization;
    if (!browserSession && req.headers.authorization !== 'Bearer ' + TOKEN) {
      res.writeHead(401, { ...baseHeaders, 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: 'Unauthorized' }));
      return;
    }
    if (req.method === 'GET' && url.pathname === '/api/console/state') {
      res.writeHead(200, { ...baseHeaders, 'Content-Type': 'application/json' });
      res.end(JSON.stringify(store.currentState()));
      return;
    }
    if (req.method === 'POST' && url.pathname === '/api/command') {
      const chunks = [];
      req.on('data', c => chunks.push(c));
      req.on('end', () => {
        const body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
        const key = req.headers['idempotency-key'] || '';
        const out = store.handleCommand(body.name, body.arguments || {}, key);
        res.writeHead(out.status, { ...baseHeaders, 'Content-Type': 'application/json' });
        res.end(JSON.stringify(out.body));
      });
      return;
    }
    res.writeHead(404, { ...baseHeaders, 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ error: 'Not found' }));
  });

  return new Promise((resolvePromise, reject) => {
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      resolvePromise({ server, origin: `http://127.0.0.1:${port}` });
    });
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
        const { resolve: ok, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
        else ok(msg.result);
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
    return new Promise((ok, reject) => {
      this.pending.set(id, { resolve: ok, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expr) {
    const res = await this.send('Runtime.evaluate', {
      expression: `(async () => { return (${expr}); })()`,
      awaitPromise: true,
      returnByValue: true
    });
    if (res.exceptionDetails) throw new Error(res.exceptionDetails.exception?.description || res.exceptionDetails.text);
    return res.result?.value;
  }

  async waitFor(expr, label = expr, timeoutMs = 6000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const val = await this.eval(expr);
      if (val) return val;
      await sleep(40);
    }
    const text = await this.eval('document.body.innerText.slice(0, 600)');
    throw new Error(`Timed out waiting for ${label}. Page:\n${text}`);
  }

  async setViewport(width, height, mobile = false) {
    await this.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: mobile ? 2 : 1, mobile });
    await sleep(60);
  }

  async goto(url) {
    await this.send('Page.navigate', { url });
    await this.waitFor('document.readyState === "complete"', 'document ready');
    await sleep(80);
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
    await sleep(80);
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
    await sleep(50);
  }

  async pressKey(key) {
    await this.send('Input.dispatchKeyEvent', { type: 'keyDown', key });
    await this.send('Input.dispatchKeyEvent', { type: 'keyUp', key });
    await sleep(60);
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
    await sleep(120);
    try { rmSync(this.userDataDir, { recursive: true, force: true }); } catch {}
  }
}

async function launchChrome() {
  const port = 19322 + Math.floor(Math.random() * 1000);
  const userDataDir = mkdtempSync(join(tmpdir(), 'comet-oversight-chrome-'));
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
      const page = targets.find(t => t.type === 'page' && t.webSocketDebuggerUrl);
      if (page) { wsUrl = page.webSocketDebuggerUrl; break; }
    } catch {}
    await sleep(100);
  }
  assert.ok(wsUrl, `Failed to connect to headless Chrome (${CHROME_BIN})`);
  const ws = new WebSocket(wsUrl);
  await new Promise((ok, reject) => {
    ws.addEventListener('open', ok, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  const browser = new CDPBrowser(proc, ws, userDataDir);
  await browser.send('Page.enable');
  await browser.send('Runtime.enable');
  await browser.send('Log.enable');
  return browser;
}

async function run() {
  const store = createFixtureStore();
  const { server, origin } = await startServer(store);
  const browser = await launchChrome();

  try {
    // Verify the email path before continuing the existing token-only tests.
    await browser.setViewport(390, 844, true);
    await browser.goto(origin + '/');
    await browser.waitFor("document.querySelector('#entry input[type=email]')?.offsetWidth > 0", 'email sign-in');
    await browser.type('#entry input[type=email]', 'owner@example.invalid');
    await browser.eval("document.querySelector('#entry input[type=email]').form.requestSubmit()");
    await browser.waitFor('/inbox|if .*access|check your email/i.test(document.body.innerText)', 'generic acknowledgement');
    assert.equal(signIn.email, 'owner@example.invalid');
    assert.equal(await browser.eval('document.documentElement.scrollWidth > innerWidth'), false);
    const code = 'a'.repeat(64);
    await browser.goto(origin + '/#login=' + code);
    await browser.waitFor('/Continue/i.test(document.body.innerText)', 'same-tab confirmation');
    assert.equal(await browser.eval('location.hash'), '');
    assert.equal(signIn.code, '');
    await browser.goto('about:blank');
    await browser.goto(origin + '/#login=' + code);
    await browser.waitFor('/Continue/i.test(document.body.innerText)', 'confirmation visible');
    assert.equal(await browser.eval('location.hash'), '');
    assert.equal(signIn.code, '', 'page load does not spend the link');
    await browser.eval('[...document.querySelectorAll("#entry button")].find(b => b.offsetWidth && /Continue/i.test(b.innerText)).click()');
    await browser.waitFor('!document.getElementById("shell").hidden', 'cookie session');
    assert.equal(signIn.code, code);
    assert.equal(await browser.eval('sessionStorage.length + localStorage.length'), 0);
    await browser.setViewport(1280, 860, false);
    await browser.goto(origin + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'cookie session restored');
    await browser.click('#accountBtn');
    await browser.click('[data-do="signOut"]');
    await browser.waitFor('!document.getElementById("entry").hidden', 'signed out');
    assert.ok(signIn.loggedOut);
    signIn.enabled = false;
    await browser.goto(origin + '/');
    await browser.waitFor('!document.getElementById("entry").hidden', 'login visible');
    await browser.type('#token', TOKEN);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('!document.getElementById("shell").hidden && document.querySelector("#main h1")?.textContent === "Inbox"', 'logged in');

    // 1. S.outreach absent -> feature completely omitted
    assert.equal(await browser.eval('!!document.querySelector(".outreach-strip")'), false, 'No paused strip when S.outreach absent');
    await browser.click('[data-do="nav:Settings"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Settings"', 'Settings without outreach');
    assert.equal(await browser.eval('document.querySelectorAll(".chooser button").length'), 3, 'Only 3 Settings tabs when S.outreach absent');
    assert.equal(await browser.eval('!!document.querySelector(\'[data-do="setTab:3"]\')'), false, 'No Outreach tab when S.outreach absent');

    // 2. Enable S.outreach (prospects OFF, autonomy OFF, owner test route still active)
    store.setIncludeOutreach(true);
    await browser.click('[data-do="nav:Inbox"]');
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('!!document.querySelector(".outreach-strip.paused")', 'Paused strip rendered on Inbox');

    // Confirm canary secrets never appear in DOM anywhere
    const inboxHtml = await browser.eval('document.body.innerHTML');
    assert.equal(inboxHtml.includes(CANARY_SECRET), false, 'Canary secret must never appear in DOM');
    const stripText = await browser.eval('document.querySelector(".outreach-strip")?.innerText || ""');
    assert.ok(stripText.includes('Prospect outreach paused'), 'Paused state prominent on Inbox');
    assert.ok(stripText.includes('Owner test route remains available'), 'Owner test route remains visible when prospects off');
    await browser.screenshot('oversight-inbox-desktop.png');

    // 3. Navigate via Inbox paused strip -> Settings -> Outreach authority, and verify Escape returns to Inbox
    await browser.click('[data-do="goOutreachSettings"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Settings" && !!document.querySelector(".outreach-posture.paused")', 'Outreach authority tab open');
    const settingsText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(settingsText.includes('Prospect outreach & autonomy are paused'), 'Prominent paused posture in Settings');
    assert.ok(settingsText.includes('Owner test route remains active separately'), 'Owner test route preserved in Settings');
    assert.ok(settingsText.includes('RESEND EMAIL') && settingsText.includes('Ready'), 'Resend readiness shown');
    assert.ok(settingsText.includes('Only the test address can receive newsletters.'));
    assert.ok(settingsText.includes('Resend ready'), 'Outreach authority handoffs show Resend ready');
    assert.equal(/\bSES\b/i.test(settingsText), false, 'Outreach authority must not show SES labels');
    assert.ok(settingsText.includes('LINKEDIN') && settingsText.includes('Authorized'), 'LinkedIn readiness shown');
    assert.ok(settingsText.includes('Codex') && settingsText.includes('Owner Test Mail'), 'Existing agent and sender accounts read');
    assert.equal((await browser.eval('document.body.innerHTML')).includes(CANARY_SECRET), false, 'No canary secret in Settings');
    await browser.screenshot('oversight-settings-desktop.png');

    // Verify Escape back-navigation returns to Inbox cleanly
    await browser.eval('document.activeElement?.blur()');
    await browser.pressKey('Escape');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox"', 'Escape returned to Inbox');

    // Return to Settings -> Outreach authority for grant lifecycle tests
    await browser.click('[data-do="goOutreachSettings"]');
    await browser.waitFor('!!document.querySelector(".outreach-posture.paused")', 'Back in Outreach authority');

    // Progressive disclosure: inactive grant hidden by default, shown under All
    assert.equal(await browser.eval(`!!document.querySelector('[data-grant-id="${store.ids.grantActive}"]')`), true, 'Active grant visible');
    assert.equal(await browser.eval(`!!document.querySelector('[data-grant-id="${store.ids.grantRevoked}"]')`), false, 'Revoked grant hidden under Active filter');
    await browser.click('[data-do="grantScope:1"]');
    await browser.waitFor(`!!document.querySelector('[data-grant-id="${store.ids.grantRevoked}"]')`, 'Revoked grant visible under All');
    await browser.click('[data-do="grantScope:0"]');

    // Create grant: verify exact confirmed fields (email/linkedin, scope campaign default vs standing,
    // campaign.audience_id linking + audience_version, max_new_contacts_per_day default 25)
    // and confirm server validation error surfaces in #formError without closing modal.
    await browser.click('[data-do="newGrant"]');
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("grantForm")', 'New grant modal open');
    assert.equal(await browser.eval('document.getElementById("grantForm").innerText.includes("JSON")'), false, 'No generic JSON editor in grant form');
    assert.deepEqual(
      await browser.eval('[...document.querySelectorAll("#grantChannel option")].map(o => o.value)'),
      ['email', 'linkedin'],
      'Grant channels strictly limited to email and linkedin'
    );
    assert.deepEqual(
      await browser.eval('[...document.querySelectorAll("#grantScopeSelect option")].map(o => ({ value: o.value, disabled: o.disabled }))'),
      [
        { value: 'campaign', disabled: false },
        { value: 'standing', disabled: true }
      ],
      'Grant scope defaults to campaign; standing disabled while client is in Review mode'
    );
    assert.equal(await browser.eval('document.getElementById("grantScopeSelect")?.value'), 'campaign', 'Default grant scope is campaign');
    assert.equal(await browser.eval('document.querySelector("#grantForm input[name=max_new_contacts_per_day]")?.value'), '25', 'max_new_contacts_per_day defaults to 25');
    assert.equal(await browser.eval('document.getElementById("grantAudience")?.value'), store.ids.audiencePilot, 'Audience linked to first campaign.audience_id');
    assert.equal(await browser.eval('document.getElementById("grantAudienceVersion")?.value'), '3', 'audience_version synced from linked audience');

    await browser.type('#grantForm input[name="max_new_contacts_per_day"]', '999');
    await browser.click('#grantForm button[type="submit"]');
    await browser.waitFor('document.getElementById("formError")?.textContent.includes("Server policy rejected daily cap 999")', 'Server validation error displayed');
    browser.errors = browser.errors.filter(e => !e.includes('status of 400'));

    // Switch campaign -> verify audience & audience_version follow campaign.audience_id; switch channel -> linkedin sender + human LinkedIn approval note
    await browser.type('#grantCampaign', store.ids.campaignFollowup);
    assert.equal(await browser.eval('document.getElementById("grantAudience")?.value'), store.ids.audienceSecond, 'Audience updated to second campaign.audience_id');
    assert.equal(await browser.eval('document.getElementById("grantAudienceVersion")?.value'), '5', 'audience_version updated to 5');
    await browser.type('#grantChannel', 'linkedin');
    assert.ok(
      await browser.eval('!document.getElementById("grantChannelHint").hidden && document.getElementById("grantChannelHint").innerText.includes("Human LinkedIn approval")'),
      'Selecting LinkedIn channel shows explicit human LinkedIn approval notice'
    );
    await browser.type('#grantForm input[name="max_new_contacts_per_day"]', '25');
    await browser.type('#grantForm input[name="max_touches"]', '4');
    await browser.type('#grantForm input[name="total_budget"]', '80');
    await browser.click('#grantForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Outreach grants (2 active)")', 'Created grant reflected after refresh');
    const createCmd = store.commands.findLast(c => c.name === 'grant_save');
    assert.ok(createCmd.idempotencyKey, 'grant_save sent Idempotency-Key');
    assert.equal('audience_id' in createCmd.arguments, false, 'grant_save create must NOT send audience_id');
    assert.equal('scope' in createCmd.arguments, false, 'Default campaign grant omits optional scope for backward compatibility');
    assert.equal(createCmd.arguments.agent_id, store.ids.agentCodex);
    assert.equal(createCmd.arguments.campaign_id, store.ids.campaignFollowup);
    assert.equal(createCmd.arguments.audience_version, 5);
    assert.equal(createCmd.arguments.sender_id, store.ids.senderLinkedin);
    assert.equal(createCmd.arguments.channel, 'linkedin');
    assert.equal(createCmd.arguments.max_new_contacts_per_day, 25);
    assert.equal(createCmd.arguments.max_touches, 4);
    assert.equal(createCmd.arguments.total_budget, 80);
    assert.ok(createCmd.arguments.expires_at, 'expires_at included');

    // 3b. Settings -> External clients: Review / Campaign / Autonomous selector, keyboard nav, confirmation,
    // persistence across full page reload, independent Blocked override, disabled-delivery warnings,
    // human LinkedIn approval distinction, and Standing grant issuance!
    await browser.click('[data-do="setTab:0"]');
    await browser.waitFor('!!document.getElementById("autonomyModeGroup")', 'Autonomy mode selector rendered');

    const initialClientText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(initialClientText.includes('Outreach autonomy'), 'Outreach autonomy heading visible');
    assert.ok(initialClientText.includes('Review') && initialClientText.includes('Campaign') && initialClientText.includes('Autonomous'), 'All 3 autonomy choices visible');
    assert.ok(initialClientText.includes('Prospect delivery is off (restricted live test)'), 'Disabled prospect delivery warning shown');
    assert.ok(initialClientText.includes('Autonomous grants paused on server'), 'Paused server autonomy warning shown');
    assert.ok(initialClientText.includes('Human LinkedIn approval'), 'Human LinkedIn approval explicitly distinguished');
    assert.ok(initialClientText.includes('Effective access') && initialClientText.includes('Review required'), 'Actual effective status shown');
    assert.equal(await browser.eval('document.querySelector(\'[data-autonomy-mode="review"]\')?.getAttribute("aria-checked")'), 'true', 'Review initially checked');
    assert.equal(await browser.eval('document.getElementById("blockMessagingSwitch")?.getAttribute("aria-checked")'), 'false', 'Block messaging initially off');

    // Keyboard navigation on radiogroup moves focus cleanly without mutating state
    await browser.eval('document.querySelector(\'[data-autonomy-mode="review"]\').focus()');
    await browser.pressKey('ArrowRight');
    assert.equal(await browser.eval('document.activeElement?.dataset?.autonomyMode'), 'campaign', 'ArrowRight moved focus to Campaign');
    await browser.pressKey('ArrowRight');
    assert.equal(await browser.eval('document.activeElement?.dataset?.autonomyMode'), 'autonomous', 'ArrowRight moved focus to Autonomous');
    await browser.pressKey('ArrowLeft');
    assert.equal(await browser.eval('document.activeElement?.dataset?.autonomyMode'), 'campaign', 'ArrowLeft moved focus back to Campaign');
    assert.equal(store.commands.filter(c => c.name === 'agent_set').length, 0, 'Arrow keys alone do not submit agent_set');

    // Cancel confirmation modal -> no mutation
    await browser.click('[data-do="selectAutonomyMode:campaign"]');
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Switch Codex to Campaign mode?")', 'Campaign confirmation modal open');
    const confirmCampText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(confirmCampText.includes('Server autonomous outreach is off') && confirmCampText.includes('Human LinkedIn approval'), 'Confirmation includes disabled autonomy warning and human LinkedIn distinction');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Confirmation cancelled');
    assert.equal(store.commands.filter(c => c.name === 'agent_set').length, 0, 'Cancelling confirmation sends no agent_set');
    assert.equal(await browser.eval('document.querySelector(\'[data-autonomy-mode="review"]\')?.getAttribute("aria-checked")'), 'true', 'Review remains selected after cancel');

    // Server refusal -> inline error in modal, zero fake optimistic update
    store.setFailNextAgentSet('Server refused mode change');
    await browser.click('[data-do="selectAutonomyMode:campaign"]');
    await browser.waitFor('document.getElementById("pop").open', 'Confirm modal reopened');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('document.getElementById("formError")?.textContent.includes("Server refused mode change")', 'Server refusal shown in confirmation modal');
    browser.errors = browser.errors.filter(e => !e.includes('status of 400'));
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Modal closed after refusal');
    assert.equal(await browser.eval('document.querySelector(\'[data-autonomy-mode="review"]\')?.getAttribute("aria-checked")'), 'true', 'Persisted Review unchanged after server error');

    // Persist Review -> Campaign and verify across full browser reload!
    await browser.click('[data-do="selectAutonomyMode:campaign"]');
    await browser.waitFor('document.getElementById("pop").open', 'Campaign confirm open');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('!document.getElementById("pop").open && document.querySelector(\'[data-autonomy-mode="campaign"]\')?.getAttribute("aria-checked") === "true"', 'Campaign persisted');
    const campModeCmd = store.commands.findLast(c => c.name === 'agent_set');
    assert.ok(campModeCmd.idempotencyKey, 'agent_set sent Idempotency-Key');
    assert.deepEqual(campModeCmd.arguments, {
      id: store.ids.agentCodex,
      enabled: true,
      can_write: true,
      can_publish: true,
      send_mode: 'allow',
      autonomy_mode: 'campaign'
    });

    // Reload entire browser page -> verify Campaign persisted from server state
    await browser.goto(origin + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell');
    await browser.click('[data-do="nav:Settings"]');
    await browser.waitFor('document.querySelector(\'[data-autonomy-mode="campaign"]\')?.getAttribute("aria-checked") === "true"', 'Campaign mode persisted across full page reload');

    // Persist Campaign -> Autonomous and verify across full browser reload!
    await browser.click('[data-do="selectAutonomyMode:autonomous"]');
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Switch Codex to Autonomous mode?")', 'Autonomous confirm open');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('!document.getElementById("pop").open && document.querySelector(\'[data-autonomy-mode="autonomous"]\')?.getAttribute("aria-checked") === "true"', 'Autonomous persisted');
    const autoModeCmd = store.commands.findLast(c => c.name === 'agent_set');
    assert.deepEqual(autoModeCmd.arguments, {
      id: store.ids.agentCodex,
      enabled: true,
      can_write: true,
      can_publish: true,
      send_mode: 'allow',
      autonomy_mode: 'autonomous'
    });

    await browser.goto(origin + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell after Autonomous');
    await browser.click('[data-do="nav:Settings"]');
    await browser.waitFor('document.querySelector(\'[data-autonomy-mode="autonomous"]\')?.getAttribute("aria-checked") === "true"', 'Autonomous mode persisted across full page reload');
    await browser.screenshot('oversight-settings-autonomy-desktop.png');

    // Independent Blocked choice (send_mode: 'deny') preserves stored Autonomous preference across reload!
    await browser.click('[data-do="toggleBlockMessaging"]');
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Block all messaging for Codex?")', 'Block messaging confirm open');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("blockMessagingSwitch")?.getAttribute("aria-checked") === "true"', 'Independent block persisted');
    const blockCmd = store.commands.findLast(c => c.name === 'agent_set');
    assert.deepEqual(blockCmd.arguments, {
      id: store.ids.agentCodex,
      enabled: true,
      can_write: true,
      can_publish: true,
      send_mode: 'deny'
    }, 'Blocking sends send_mode=deny without conflicting autonomy_mode');

    // Reload browser while blocked -> confirm Blocked persists, all 3 mode radios unchecked, Autonomous marked Saved
    await browser.goto(origin + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell while blocked');
    await browser.click('[data-do="nav:Settings"]');
    await browser.waitFor('document.getElementById("blockMessagingSwitch")?.getAttribute("aria-checked") === "true"', 'Independent blocked state persisted across reload');
    assert.deepEqual(
      await browser.eval('[...document.querySelectorAll("[data-autonomy-mode]")].map(el => el.getAttribute("aria-checked"))'),
      ['false', 'false', 'false'],
      'No autonomy radio appears active while independently blocked'
    );
    assert.equal(
      await browser.eval('document.querySelector(\'[data-autonomy-mode="autonomous"]\')?.classList.contains("is-saved")'),
      true,
      'Saved underlying Autonomous preference remains visible while blocked'
    );
    const blockedText = await browser.eval('document.getElementById("effectiveAccessSummary")?.innerText || ""');
    assert.ok(blockedText.includes('Blocked (deny)') && blockedText.includes('Saved Autonomous preference stays inactive'), 'Effective status reflects independent blocked override');

    // Toggle unrelated permission (can_publish) while blocked -> preserves send_mode='deny'
    await browser.click('[data-do="togglePerm:can_publish"]');
    await browser.waitFor('document.getElementById("pop").open', 'can_publish confirm while blocked');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('!document.getElementById("pop").open', 'can_publish saved while blocked');
    assert.equal(store.commands.findLast(c => c.name === 'agent_set').arguments.send_mode, 'deny', 'Unrelated toggle preserves independent blocked send_mode=deny');
    await browser.click('[data-do="togglePerm:can_publish"]');
    await browser.waitFor('document.getElementById("pop").open', 'Restore can_publish confirm');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Restored can_publish');

    // Unblock messaging -> restores Autonomous mode with confirmation and persists across reload!
    await browser.click('[data-do="toggleBlockMessaging"]');
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Unblock messaging for Codex?") && document.getElementById("pop").innerText.includes("Autonomous mode")', 'Unblock confirm shows restored Autonomous mode');
    await browser.click('[data-do="applyPolicy"]');
    await browser.waitFor('!document.getElementById("pop").open && document.querySelector(\'[data-autonomy-mode="autonomous"]\')?.getAttribute("aria-checked") === "true"', 'Unblocked into Autonomous');
    const unblockCmd = store.commands.findLast(c => c.name === 'agent_set');
    assert.deepEqual(unblockCmd.arguments, {
      id: store.ids.agentCodex,
      enabled: true,
      can_write: true,
      can_publish: true,
      send_mode: 'allow',
      autonomy_mode: 'autonomous'
    });

    // Verify pure simulation mode shows explicit disabled delivery warning + effective status
    store.setSimulationMode('simulation', false, 0);
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("External delivery is disabled")', 'Simulation mode shows explicit disabled delivery warning');
    const simClientText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(simClientText.includes('Disabled (simulation)'), 'Effective facts show Disabled (simulation)');
    store.setSimulationMode('restricted', true, 1);

    // Verify LinkedIn not-authorized state still distinguishes human LinkedIn approval
    store.setLinkedinAuthorized(false);
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("LinkedIn is not authorized on the server")', 'Not-authorized LinkedIn distinction shown');
    store.setLinkedinAuthorized(true);
    await browser.click('[data-do="refreshNow"]');

    // Mobile 390x844 QA on Settings -> External clients (autonomy cards + independent block + effective status)
    await browser.setViewport(390, 844, true);
    await browser.screenshot('oversight-settings-autonomy-mobile.png');
    const mobileAutonomy = await browser.eval(`(() => {
      const cards = [...document.querySelectorAll('.mode-card')];
      const blockSw = document.getElementById('blockMessagingSwitch');
      return {
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
        cardCount: cards.length,
        minCardHeight: Math.min(...cards.map(c => c.getBoundingClientRect().height)),
        stacked: cards.length === 3 && cards[1].getBoundingClientRect().top > cards[0].getBoundingClientRect().top,
        blockVisible: Boolean(blockSw && blockSw.getBoundingClientRect().width > 0)
      };
    })()`);
    assert.equal(mobileAutonomy.overflow, false, 'Mobile Settings External clients has zero horizontal overflow');
    assert.equal(mobileAutonomy.cardCount, 3, 'All 3 autonomy cards rendered on mobile');
    assert.ok(mobileAutonomy.minCardHeight >= 44, `Mobile autonomy mode card height ${mobileAutonomy.minCardHeight} < 44px`);
    assert.equal(mobileAutonomy.stacked, true, 'Autonomy mode cards stack vertically on 390px mobile');
    assert.equal(mobileAutonomy.blockVisible, true, 'Independent block switch visible on mobile');
    await browser.setViewport(1280, 860, false);

    // Issue a Standing grant while Codex is in Autonomous mode -> verify anchor campaign, frozen audience,
    // scope='standing' sent in grant_save, persistence across full page reload, and Helper disables standing!
    await browser.click('[data-do="setTab:3"]');
    await browser.waitFor('!!document.querySelector("[data-do=\\"newGrant\\"]")', 'Back in Outreach authority with Autonomous client');
    await browser.click('[data-do="newGrant"]');
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("grantForm")', 'New grant modal open for standing scope');
    assert.equal(
      await browser.eval('document.querySelector(\'#grantScopeSelect option[value="standing"]\')?.disabled'),
      false,
      'Standing grant scope enabled when selected client is in Autonomous mode'
    );
    await browser.type('#grantScopeSelect', 'standing');
    assert.equal(await browser.eval('document.getElementById("grantCampaignLabel")?.textContent'), 'Anchor campaign', 'Standing scope labels campaign as Anchor campaign');
    assert.ok(
      await browser.eval('document.getElementById("grantScopeHint")?.innerText.includes("same frozen audience") || document.getElementById("grantScopeHint")?.innerText.includes("frozen audience snapshot across campaigns")'),
      'Standing scope explains cross-campaign frozen audience'
    );

    // Switching client to Helper (blocked / disabled) automatically disables standing and resets to campaign
    await browser.type('#grantAgent', store.ids.agentHelper);
    assert.equal(await browser.eval('document.getElementById("grantScopeSelect")?.value'), 'campaign', 'Non-autonomous client resets scope to campaign');
    assert.equal(await browser.eval('document.querySelector(\'#grantScopeSelect option[value="standing"]\')?.disabled'), true, 'Standing disabled for non-autonomous client');

    // Switch back to Codex (Autonomous), choose Standing + anchor campaign + email sender, and persist!
    await browser.type('#grantAgent', store.ids.agentCodex);
    await browser.type('#grantScopeSelect', 'standing');
    await browser.type('#grantCampaign', store.ids.campaignFollowup);
    await browser.type('#grantChannel', 'email');
    await browser.click('#grantForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && !!document.querySelector(\'[data-grant-scope="standing"]\')', 'Standing grant created and rendered');
    const standingCmd = store.commands.findLast(c => c.name === 'grant_save');
    assert.equal(standingCmd.arguments.scope, 'standing', 'grant_save sent scope=standing');
    assert.equal(standingCmd.arguments.campaign_id, store.ids.campaignFollowup, 'Standing grant still requires and sends anchor campaign_id');
    assert.equal(standingCmd.arguments.audience_version, 5, 'Standing grant freezes linked audience_version');

    // Full page reload -> confirm Standing grant card & anchor campaign persist!
    await browser.goto(origin + '/');
    await browser.waitFor('!document.getElementById("shell").hidden', 'Reloaded shell after standing grant');
    await browser.click('[data-do="nav:Settings"]');
    await browser.click('[data-do="setTab:3"]');
    await browser.waitFor('!!document.querySelector(\'[data-grant-scope="standing"]\')', 'Standing grant persisted across full page reload');
    const standingCardText = await browser.eval('document.querySelector(\'[data-grant-scope="standing"]\')?.innerText || ""');
    assert.ok(standingCardText.includes('Standing · Frozen audience'), 'Standing scope chip displayed');
    assert.ok(standingCardText.includes('Anchor campaign: Q1 LinkedIn Follow-up'), 'Anchor campaign displayed on standing card');
    assert.ok(standingCardText.includes('Frozen audience (across campaigns): Fictional LinkedIn Cohort (v5)'), 'Cross-campaign frozen audience displayed');

    // Revoke the standing grant so remaining active counts match downstream checks
    const standingGrantId = await browser.eval('document.querySelector(\'[data-grant-scope="standing"]\')?.dataset?.grantId');
    await browser.click(`[data-do="revokeGrant:${standingGrantId}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("grantRevokeForm")', 'Revoke standing grant modal open');
    assert.ok(await browser.eval('document.getElementById("pop").innerText.includes("Standing (same frozen audience across campaigns)")'), 'Revoke modal shows standing scope');
    await browser.click('#grantRevokeForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-grant-id="${standingGrantId}"]')`, 'Standing grant revoked');

    // Edit existing grant -> verify ONLY {id, version, expires_at, max_new_contacts_per_day, max_touches, total_budget}
    await browser.click(`[data-do="editGrant:${store.ids.grantActive}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("grantForm")', 'Edit grant modal open');
    await browser.type('#grantForm input[name="max_new_contacts_per_day"]', '15');
    await browser.click('#grantForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Edited grant saved');
    const editCmd = store.commands.findLast(c => c.name === 'grant_save');
    assert.deepEqual(
      Object.keys(editCmd.arguments).sort(),
      ['expires_at', 'id', 'max_new_contacts_per_day', 'max_touches', 'total_budget', 'version']
    );
    assert.equal(editCmd.arguments.id, store.ids.grantActive);
    assert.equal(editCmd.arguments.version, 1);
    assert.equal(editCmd.arguments.max_new_contacts_per_day, 15);

    // Revoke existing grant -> verify exact {id, version} payload on grant_revoke
    await browser.click(`[data-do="revokeGrant:${store.ids.grantActive}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("grantRevokeForm")', 'Revoke grant modal open');
    await browser.click('#grantRevokeForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-grant-id="${store.ids.grantActive}"]')`, 'Revoked grant removed from Active view');
    const revokeCmd = store.commands.findLast(c => c.name === 'grant_revoke');
    assert.deepEqual(revokeCmd.arguments, { id: store.ids.grantActive, version: 2 });

    // Confirm NO manual LinkedIn add form exists in Settings
    assert.equal(await browser.eval('!!document.querySelector(\'[data-do="openManualLinkedinDraft"]\')'), false, 'No manual LinkedIn add form exists');

    // Verify Accounts & Unipile tab still shows live test route sender cleanly
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Owner Test Mail")', 'Accounts tab still intact');

    // 4. Inbox -> Newsletter reject (approve: false) even when Resend is paused/not ready (and ignores any stale ses_ready), AND authorize (approve: true)
    store.setResendReady(false);
    store.setLegacySesReady(true);
    await browser.click('[data-do="setTab:3"]');
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Connect Resend to send newsletters.")', 'Outreach authority shows Resend not ready even if stale ses_ready is present');
    const notReadySettingsText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(notReadySettingsText.includes('RESEND EMAIL') && notReadySettingsText.includes('Not ready') && notReadySettingsText.includes('Resend not ready'), 'Settings shows Resend not ready');
    assert.equal(/\bSES\b/i.test(notReadySettingsText), false, 'Settings must not show SES when Resend is not ready');
    store.setLegacySesReady(undefined);

    await browser.click('[data-do="nav:Inbox"]');
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor(`!!document.querySelector('[data-do="toggleCard:outreach_edition:${store.ids.editionReject}"]')`, 'Pending rejectable edition in Inbox');
    const rejExpanded = await browser.eval(`document.querySelector('[data-do="toggleCard:outreach_edition:${store.ids.editionReject}"]')?.getAttribute('aria-expanded')`);
    if (rejExpanded !== 'true') await browser.click(`[data-do="toggleCard:outreach_edition:${store.ids.editionReject}"]`);
    const rejCardText = await browser.eval(`document.querySelector('[data-outreach-edition="${store.ids.editionReject}"]')?.innerText || ""`);
    assert.ok(rejCardText.includes('Resend not ready') && rejCardText.includes('Resend is not ready yet.'), 'Newsletter card shows Resend not ready');
    assert.equal(/\bSES\b/i.test(rejCardText), false, 'Newsletter card must not mention SES');
    assert.equal(await browser.eval(`document.querySelector('[data-do="openNewsletterReject:${store.ids.editionReject}"]')?.disabled`), false, 'Reject enabled even when Resend is paused/not ready');
    await browser.click(`[data-do="openNewsletterReject:${store.ids.editionReject}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("newsletterAuthorizeForm")', 'Newsletter reject modal open');
    const rejModalText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(rejModalText.includes('Resend not ready') && rejModalText.includes('when Resend is paused or not ready'), 'Newsletter reject modal shows Resend status');
    assert.equal(/\bSES\b/i.test(rejModalText), false, 'Newsletter reject modal must not mention SES');
    await browser.click('#newsletterAuthSubmit');
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="openNewsletterReject:${store.ids.editionReject}"]')`, 'Rejected edition left pending queue');
    const rejCmd = store.commands.findLast(c => c.name === 'newsletter_authorize');
    assert.deepEqual(rejCmd.arguments, {
      id: store.ids.editionReject,
      approve: false,
      content_sha256: store.EDITION_REJECT_SHA256
    });

    // Re-enable Resend ready and authorize main pending edition (approve: true)
    store.setResendReady(true);
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor(`!!document.querySelector('[data-do="toggleCard:outreach_edition:${store.ids.editionPending}"]')`, 'Pending newsletter in Inbox');
    const edExpanded = await browser.eval(`document.querySelector('[data-do="toggleCard:outreach_edition:${store.ids.editionPending}"]')?.getAttribute('aria-expanded')`);
    if (edExpanded !== 'true') await browser.click(`[data-do="toggleCard:outreach_edition:${store.ids.editionPending}"]`);
    const edCardText = await browser.eval(`document.querySelector('[data-outreach-edition="${store.ids.editionPending}"]')?.innerText || ""`);
    assert.ok(edCardText.includes('Winter launch checklist for teams'), 'Newsletter card shows subject');
    assert.ok(edCardText.includes('Three onboarding updates for winter'), 'Newsletter card shows heading');
    assert.ok(edCardText.includes('Fictional release summary for opted-in teams'), 'Newsletter card shows preheader');
    assert.ok(edCardText.includes('Product notes'), 'Newsletter card shows topic');
    assert.ok(edCardText.includes('three fictional notes'), 'Newsletter card shows body_text');
    assert.ok(edCardText.includes('42 exact'), 'Newsletter card shows exact recipient count');
    assert.ok(edCardText.includes('Dec 29, 2026'), 'Newsletter card shows scheduled_at date');
    assert.ok(edCardText.includes('Pending authorization'), 'Newsletter card shows delivery status');
    assert.ok(edCardText.includes('Resend ready'), 'Newsletter card shows Resend ready');
    assert.equal(/\bSES\b/i.test(edCardText), false, 'Authorized-pending newsletter card must not mention SES');

    await browser.click(`[data-do="openNewsletterAuthorize:${store.ids.editionPending}"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("newsletterAuthorizeForm")', 'Newsletter confirmation modal open');
    assert.equal(await browser.eval('document.getElementById("newsletterAuthSubmit").disabled'), true, 'Authorize submit disabled until explicit checkbox checked');
    const modalText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(modalText.includes('42 recipients') && modalText.includes('Dec 29, 2026') && modalText.includes(store.EDITION_SHA256), 'Confirmation reiterates exact count, scheduled date, and content_sha256');
    assert.ok(modalText.includes('Only the test address can receive this edition.'));
    assert.ok(modalText.includes('Resend ready'), 'Authorize modal shows Resend ready');
    assert.equal(/\bSES\b/i.test(modalText), false, 'Authorize modal must not mention SES');
    await browser.click('#confirmNewsletterAuth');
    assert.equal(await browser.eval('document.getElementById("newsletterAuthSubmit").disabled'), false, 'Authorize submit enabled after check');
    await browser.click('#newsletterAuthSubmit');
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="openNewsletterAuthorize:${store.ids.editionPending}"]')`, 'Authorized edition left pending queue');
    const authCmd = store.commands.findLast(c => c.name === 'newsletter_authorize');
    assert.ok(authCmd.idempotencyKey, 'newsletter_authorize sent Idempotency-Key');
    assert.deepEqual(authCmd.arguments, {
      id: store.ids.editionPending,
      approve: true,
      content_sha256: store.EDITION_SHA256
    });

    // 5. Inbox -> Manual LinkedIn invitation handoff (mark sent & cancel, copy/draft, unsafe URL guard, NEVER auto-send)
    const invExpanded = await browser.eval(`document.querySelector('[data-do="toggleCard:outreach_invite:${store.ids.inviteValid}"]')?.getAttribute('aria-expanded')`);
    if (invExpanded !== 'true') await browser.click(`[data-do="toggleCard:outreach_invite:${store.ids.inviteValid}"]`);
    const invCardText = await browser.eval(`document.querySelector('[data-outreach-invite="${store.ids.inviteValid}"]')?.innerText || ""`);
    assert.ok(invCardText.includes('Manual handoff · Never auto-sent'), 'Invitation card explicitly states never auto-sent');
    assert.equal(await browser.eval(`document.querySelector('[data-outreach-invite="${store.ids.inviteValid}"] a[href="https://www.linkedin.com/in/priya-shah-fictional"]')?.getAttribute('rel')`), 'noopener noreferrer', 'Safe external LinkedIn link with noopener noreferrer');

    // Adjust local draft text + copy link, note draft, and message draft
    assert.ok(invCardText.includes('sharing the one-page onboarding note next'), 'Invitation card shows message_draft');
    await browser.click(`[data-outreach-invite="${store.ids.inviteValid}"] details summary`);
    await browser.type(`[data-invite-draft="${store.ids.inviteValid}"]`, 'Hi Priya — tailored manual note.');
    const previewTxt = await browser.eval(`document.querySelector('[data-invite-preview="${store.ids.inviteValid}"]')?.textContent || ""`);
    assert.equal(previewTxt, 'Hi Priya — tailored manual note.', 'Draft preview updated live');
    await browser.click(`[data-do="copyInviteLink:${store.ids.inviteValid}"]`);
    await browser.click(`[data-do="copyInviteDraft:${store.ids.inviteValid}"]`);
    await browser.click(`[data-do="copyInviteMessage:${store.ids.inviteValid}"]`);

    // Mark sent manually (requires explicit confirmation checkbox) -> exact {id, version, status:'sent'}
    await browser.click(`[data-do="openInviteRecord:${store.ids.inviteValid}:sent"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("inviteRecordForm")', 'Mark sent modal open');
    assert.equal(await browser.eval('document.getElementById("inviteRecordSubmit").disabled'), true, 'Mark sent disabled until checkbox confirmed');
    await browser.click('#confirmInviteSent');
    await browser.click('#inviteRecordSubmit');
    await browser.waitFor(`!document.getElementById("pop").open && !document.querySelector('[data-do="toggleCard:outreach_invite:${store.ids.inviteValid}"]')`, 'Marked sent invitation left pending');
    const sentInvCmd = store.commands.findLast(c => c.name === 'linkedin_invitation_record');
    assert.deepEqual(sentInvCmd.arguments, { id: store.ids.inviteValid, version: 1, status: 'sent' });

    // Verify unsafe javascript: URL is refused on second invitation card, then test 390x844 mobile & cancel
    const unsafeExpanded = await browser.eval(`document.querySelector('[data-do="toggleCard:outreach_invite:${store.ids.inviteUnsafe}"]')?.getAttribute('aria-expanded')`);
    if (unsafeExpanded !== 'true') await browser.click(`[data-do="toggleCard:outreach_invite:${store.ids.inviteUnsafe}"]`);
    assert.equal(await browser.eval(`!!document.querySelector('[data-outreach-invite="${store.ids.inviteUnsafe}"] a[href^="javascript:"]')`), false, 'Unsafe javascript: URL must never be rendered');

    // 6. Mobile 390x844 checks (zero overflow + touch target height >= 44px)
    await browser.setViewport(390, 844, true);
    await browser.screenshot('oversight-inbox-mobile.png');
    const mobileInbox = await browser.eval(`(() => {
      const pri = document.querySelector('.card.open .ft .btn.pri');
      return {
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
        priHeight: pri ? pri.getBoundingClientRect().height : 0
      };
    })()`);
    assert.equal(mobileInbox.overflow, false, 'Mobile Inbox oversight has zero horizontal overflow');
    assert.ok(mobileInbox.priHeight >= 44, `Mobile primary button height ${mobileInbox.priHeight} < 44px`);

    // Cancel remaining unsafe-URL invitation on mobile -> exact {id, version, status:'cancelled'}
    await browser.click(`[data-do="openInviteRecord:${store.ids.inviteUnsafe}:cancelled"]`);
    await browser.waitFor('document.getElementById("pop").open && !!document.getElementById("inviteRecordForm")', 'Cancel invitation modal open');
    await browser.click('#inviteRecordSubmit');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("caught up")', 'Cancelled invitation left queue');
    const cancelInvCmd = store.commands.findLast(c => c.name === 'linkedin_invitation_record');
    assert.deepEqual(cancelInvCmd.arguments, { id: store.ids.inviteUnsafe, version: 2, status: 'cancelled' });

    // Check Settings -> Outreach authority on 390x844 mobile
    await browser.click('[data-do="goOutreachSettings"]');
    await browser.waitFor('!!document.querySelector(".outreach-posture.paused")', 'Mobile Outreach authority open');
    await browser.screenshot('oversight-settings-mobile.png');
    const mobileSettingsOverflow = await browser.eval('document.documentElement.scrollWidth > document.documentElement.clientWidth');
    assert.equal(mobileSettingsOverflow, false, 'Mobile Settings Outreach authority has zero horizontal overflow');

    // Verify History tab shows newly authorized edition and recorded invitations
    await browser.click('#phone [data-do="nav:Inbox"]');
    await browser.click('[data-do="scope:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Winter launch checklist for teams") && document.getElementById("main").innerText.includes("Authorized")', 'History shows authorized edition status');

    // 7. When S.outreach.prospects_enabled is true, verify NO false restricted test labels appear
    await browser.setViewport(1280, 860, false);
    store.setProspectsEnabled(true);
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.querySelector(".top .sim")?.textContent.includes("Live outreach")', 'Top bar shows Live outreach when prospects enabled');
    const topLabel = await browser.eval('document.querySelector(".top .sim")?.textContent || ""');
    assert.equal(/restricted|live test/i.test(topLabel), false, `No false restricted test label in top bar: ${topLabel}`);

    await browser.click('[data-do="workspace"]');
    await browser.waitFor('document.getElementById("pop").open', 'Workspace modal open with prospects_enabled');
    const wsLiveText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(wsLiveText.includes('Resend / LinkedIn') && wsLiveText.includes('Resend ready'), 'Workspace modal shows Resend readiness');
    assert.equal(/\bSES\b/i.test(wsLiveText), false, 'Workspace modal must not mention SES');
    assert.equal(/restricted live test|approved test recipients/i.test(wsLiveText), false, 'No false restricted test label in Workspace modal');
    await browser.click('[data-do="closeDialog"]');

    await browser.click('[data-do="nav:Settings"]');
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Live prospect outreach is enabled")', 'Accounts tab reflects live prospect outreach');
    const accountsLiveText = await browser.eval('document.getElementById("main").innerText');
    assert.equal(/restricted live test|live TEST mode|approved test recipients|Live test \(restricted\)/i.test(accountsLiveText), false, 'No false restricted test labels in Accounts tab when prospects_enabled');

    await browser.click('[data-do="setTab:3"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Live outreach senders")', 'Outreach authority tab reflects live outreach');
    const outreachLiveText = await browser.eval('document.getElementById("main").innerText');
    assert.equal(/Owner test route remains active separately|approved test recipients/i.test(outreachLiveText), false, 'No false restricted test labels in Outreach authority when prospects_enabled');
    store.setProspectsEnabled(false);

    assert.equal(browser.errors.length, 0, `Unexpected browser errors:\n${browser.errors.join('\n')}`);
    console.log('ALL OVERSIGHT CONSOLE BROWSER CHECKS PASSED');
  } finally {
    await browser.close();
    await new Promise(ok => server.close(ok));
  }
}

async function enrollment(origin) {
  assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
  const browser = await launchChrome();
  try {
    await browser.setViewport(390, 844, true);
    await browser.goto(origin + '/');
    await browser.waitFor('document.getElementById("startTrial").offsetWidth > 0');
    assert.ok(await browser.eval('document.title.includes("Harksome")'), 'Enrollment page title shows Harksome');
    assert.equal(
      await browser.eval('(() => { const img = document.querySelector("#entry img[src=\\"/brand/lockup.svg\\"][alt=\\"Harksome\\"]"); return !!img && img.complete && img.naturalWidth > 0; })()'),
      true,
      'Enrollment page renders Harksome lockup SVG'
    );
    await browser.click('#startTrial');
    await browser.type('#emailAddress', 'founder@example.invalid');
    await browser.type('#companyName', 'Fiction Agency');
    await browser.type('#signupKind', 'agency');
    await browser.screenshot('agency-signup.png');
    await browser.click('#emailLogin button');
    let link = '';
    for await (const chunk of process.stdin) link += chunk;
    assert.ok(link.startsWith(origin + '/#login='));
    await browser.goto(link);
    await browser.waitFor('document.querySelector("#continueLogin").offsetWidth > 0');
    assert.equal(await browser.eval('location.hash'), '');
    await browser.click('#continueLogin');
    await browser.waitFor('document.getElementById("ctMobileTrigger")?.offsetWidth > 0', 'mobile workspace switcher');
    assert.equal(await browser.eval('document.cookie'), '');
    await browser.click('#ctMobileTrigger');
    await browser.waitFor('document.getElementById("ctOverlay")?.offsetWidth > 0');
    await browser.screenshot('agency-mobile.png');
    assert.equal(await browser.eval('document.documentElement.scrollWidth > innerWidth'), false);
    await browser.click('[data-ct-action="close"]');
    await browser.setViewport(1280,860,false);
    await browser.click('#ctSideTrigger');
    await browser.click('[data-ct-action="toggleCreateWs"]');
    await browser.type('#ctCreateWsName', 'Northwind');
    await browser.click('[data-ct-form="createWorkspace"] button[type="submit"]');
    await browser.waitFor('document.getElementById("ctOverlay").innerText.includes("Northwind")');
    await browser.screenshot('agency-desktop.png');
    await browser.click('[data-ct-action="switchWs"]');
    await browser.waitFor('document.title.includes("Northwind")', 'switch persists after reload');
    await browser.click('#ctSideTrigger');
    await browser.click('#ctTab-inbox');
    await browser.waitFor('!document.getElementById("ctPanel").innerText.includes("Loading")');
    await browser.click('#ctTab-access');
    await browser.screenshot('agency-team.png');
    await browser.type('#ctAgentName', 'Fiction Analyst');
    await browser.click('[data-ct-form="createAgent"] button[type="submit"]');
    await browser.click('[data-ct-action="dismissAgentToken"]');
    await browser.waitFor('!document.querySelector(".ct-secret")');
    await browser.click('#ctTab-billing');
    await browser.screenshot('agency-billing.png');
    await browser.click('[data-ct-action="close"]');
    await browser.click('[data-do="nav:Settings"]');
    await browser.click('[data-do="agentMandates"]');
    await browser.click('[data-cm-agent-id]');
    await browser.click('[data-cm-op]');
    await browser.screenshot('agency-permissions.png');
    await browser.click('[data-cm-action="submit-grant"]');
    await browser.click('[data-cm-action="start-revoke"]');
    await browser.click('[data-cm-action="confirm-revoke"]');
    await browser.waitFor('!document.querySelector("[data-cm-action=start-revoke]")', 'Permission revoked');
    await browser.click('[data-cm-action="close"]');
    const target = await browser.eval("sessionStorage.getItem('comet.workspace')");
    assert.ok(target);
    const authQuery = new URLSearchParams({
      client_id: 'local-browser', response_type: 'code', redirect_uri: origin + '/test/callback',
      scope: 'mcp:read', state: 'fictional-browser-state', workspace_id: target,
      code_challenge_method: 'S256', code_challenge: 'a'.repeat(42)+'A', resource: 'https://comet.example.invalid/mcp'
    });
    await browser.goto(origin + '/oauth/authorize?' + authQuery);
    await browser.waitFor('document.querySelector("select[name=actor_id]")?.innerText.includes("Fiction Analyst")', 'OAuth workspace selection');
    assert.ok(await browser.eval('document.title.includes("Harksome")'), 'OAuth consent page title shows Harksome');
    assert.equal(
      await browser.eval('(() => { const img = document.querySelector("img[src=\\"/brand/lockup.svg\\"][alt=\\"Harksome\\"]"); return !!img && img.complete && img.naturalWidth > 0; })()'),
      true,
      'OAuth consent page renders Harksome lockup SVG'
    );
    await browser.click('button[value=approve]');
    await browser.waitFor('location.pathname === "/test/callback" && new URLSearchParams(location.search).has("code")', 'OAuth consent submitted');
    await browser.goto(origin + '/');
    await browser.waitFor('document.title.includes("Northwind")');
    console.log('PASS OAuth consent in the selected client workspace');
    await browser.click('#accountBtn');
    await browser.click('[data-do="signOut"]');
    await browser.waitFor('!document.getElementById("entry").hidden');
    await browser.goto(link);
    await browser.click('#continueLogin');
    await browser.waitFor('document.getElementById("accessError").innerText.includes("expired")');
    console.log('PASS real Rust enrollment, mobile switcher, client creation, switching and sign-out');
  } finally { await browser.close(); }
}

(process.argv[2] ? enrollment(process.argv[2]) : run()).catch(err => {
  console.error(err);
  process.exit(1);
});
