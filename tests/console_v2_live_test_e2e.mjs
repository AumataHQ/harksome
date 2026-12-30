#!/usr/bin/env node
/**
 * Focused headless Chrome E2E verification for Comet V2 restricted live TEST mode UI:
 * - Serves real web/index.html, web/app.js, web/app.css over ephemeral 127.0.0.1 loopback HTTP
 *   with zero external network requests and fictional data only.
 * - Verifies default simulation mode preserves existing simulation labels and locks.
 * - Verifies restricted live TEST mode (simulation.mode='restricted' and/or
 *   simulation.external_delivery=true) never shows misleading simulation labels across
 *   top bar, Workspace modal, Inbox, Campaigns, People, Activity, and Settings.
 * - Verifies per-sender readiness gating for enabling Unipile accounts (no live_providers_disabled
 *   blocker + credentials_configured + account_ready), explicit sender_save enabled true/false
 *   preserving sender identity, and identity-change refusal while enabling.
 * - Verifies new Unipile account sign-in + Hosted Auth UI (Open sign-in, Copy link, callback
 *   refresh, no manual token form) and restricted approved-test-recipient notices with no actual
 *   recipient allowlist data exposed.
 * - Verifies historic simulation (simulated, simulated_accepted) vs live (accepted, delivered)
 *   statuses in Campaigns, Inbox, People, Newsletters, and Activity, plus 390x844 mobile layout.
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
const APP_JS = readFileSync(join(WEB_DIR, 'app.js'), 'utf8');
const APP_CSS = readFileSync(join(WEB_DIR, 'app.css'), 'utf8');

const TOKEN = 'fictional-owner-token-v2-console-test';
const sleep = ms => new Promise(r => setTimeout(r, ms));
const uid = () => crypto.randomUUID();

const CSP_HEADER =
  "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; manifest-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";

function makeFixtureState() {
  const wsId = '11111111-1111-1111-1111-111111111111';
  const ownerId = '22222222-2222-2222-2222-222222222222';
  const agentId = '33333333-3333-3333-3333-333333333333';
  const contactId = '44444444-4444-4444-4444-444444444444';
  const audienceId = '55555555-5555-5555-5555-555555555555';
  const campaignId = '66666666-6666-6666-6666-666666666666';
  const planPendingId = '77777777-7777-7777-7777-777777777771';
  const planMixedId = '77777777-7777-7777-7777-777777777772';
  const actionPendingId = '88888888-8888-8888-8888-888888888881';
  const editionPendingId = '99999999-9999-9999-9999-999999999991';
  const editionLiveId = '99999999-9999-9999-9999-999999999992';

  const senderSimId = 'aaaa0000-0000-0000-0000-000000000001';
  const senderLockedId = 'aaaa0000-0000-0000-0000-000000000002';
  const senderNoCredsId = 'aaaa0000-0000-0000-0000-000000000003';
  const senderNotReadyId = 'aaaa0000-0000-0000-0000-000000000004';
  const senderReadyId = 'aaaa0000-0000-0000-0000-000000000005';

  const touchSimConf = 'bbbb0000-0000-0000-0000-000000000001';
  const touchSimAcc = 'bbbb0000-0000-0000-0000-000000000002';
  const touchLiveAcc = 'bbbb0000-0000-0000-0000-000000000003';
  const touchLiveDel = 'bbbb0000-0000-0000-0000-000000000004';
  const touchIssueId = 'bbbb0000-0000-0000-0000-000000000005';

  const delSimConf = 'cccc0000-0000-0000-0000-000000000001';
  const delSimAcc = 'cccc0000-0000-0000-0000-000000000002';
  const delLiveAcc = 'cccc0000-0000-0000-0000-000000000003';
  const delLiveDel = 'cccc0000-0000-0000-0000-000000000004';
  const delIssueId = 'cccc0000-0000-0000-0000-000000000005';

  const now = new Date().toISOString();

  const senders = [
    {
      id: senderSimId,
      name: 'Simulation Desk',
      channel: 'email',
      address: 'sim-desk@example.invalid',
      provider: 'simulation',
      credential_ref: null,
      enabled: true,
      daily_limit: 50,
      version: 1,
      updated_at: now,
      availability: 'simulation_only',
      readiness: {
        connection_status: 'simulation_only',
        account_ready: false,
        ready_for_delivery: false,
        credentials_configured: false,
        blockers: [],
        supported_actions: ['simulate_email'],
        unsupported_actions: [],
        limits: { mode: 'simulation_only', external_delivery: false }
      },
      unipile_account: null,
      open_connect_sessions: 0
    },
    {
      id: senderLockedId,
      name: 'Unipile Locked Blocker',
      channel: 'email',
      address: 'locked@example.invalid',
      provider: 'unipile',
      credential_ref: 'env:UNIPILE_LOCKED',
      enabled: false,
      daily_limit: 40,
      version: 1,
      updated_at: now,
      availability: 'disabled',
      readiness: {
        connection_status: 'connected',
        account_ready: true,
        ready_for_delivery: false,
        credentials_configured: true,
        blockers: ['live_providers_disabled'],
        supported_actions: ['email_send'],
        unsupported_actions: [],
        limits: { provider_flavor: 'google_oauth' }
      },
      unipile_account: {
        id: 'dddd0000-0000-0000-0000-000000000002',
        provider_account_id: 'acc_locked_1',
        provider_type: 'GOOGLE_OAUTH',
        status: 'ok',
        provider_status: 'OK',
        capabilities: { verified_identity: 'locked@example.invalid' },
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
      id: senderNoCredsId,
      name: 'Unipile Unlisted Alias',
      channel: 'email',
      address: 'unlisted@example.invalid',
      provider: 'unipile',
      credential_ref: 'env:UNIPILE_UNLISTED',
      enabled: false,
      daily_limit: 40,
      version: 1,
      updated_at: now,
      availability: 'disabled',
      readiness: {
        connection_status: 'connected',
        account_ready: true,
        ready_for_delivery: false,
        credentials_configured: false,
        blockers: ['credential_ref_not_allowlisted', 'sender_disabled'],
        supported_actions: ['email_send'],
        unsupported_actions: [],
        limits: { provider_flavor: 'google_oauth' }
      },
      unipile_account: {
        id: 'dddd0000-0000-0000-0000-000000000003',
        provider_account_id: 'acc_unlisted_1',
        provider_type: 'GOOGLE_OAUTH',
        status: 'ok',
        provider_status: 'OK',
        capabilities: { verified_identity: 'unlisted@example.invalid' },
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
      id: senderNotReadyId,
      name: 'Unipile Needs Reconnect',
      channel: 'linkedin',
      address: 'fictional-not-ready',
      provider: 'unipile',
      credential_ref: 'env:UNIPILE_NOT_READY',
      enabled: false,
      daily_limit: 20,
      version: 1,
      updated_at: now,
      availability: 'disabled',
      readiness: {
        connection_status: 'reconnect_required',
        account_ready: false,
        ready_for_delivery: false,
        credentials_configured: true,
        blockers: ['account_credentials_required', 'sender_disabled'],
        supported_actions: ['linkedin_message'],
        unsupported_actions: [],
        limits: { recommended_daily_actions_max: 100 }
      },
      unipile_account: {
        id: 'dddd0000-0000-0000-0000-000000000004',
        provider_account_id: 'acc_not_ready_1',
        provider_type: 'LINKEDIN',
        status: 'credentials_required',
        provider_status: 'CREDENTIALS',
        capabilities: { verified_identity: 'fictional-not-ready' },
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
      id: senderReadyId,
      name: 'Owner LinkedIn V2',
      channel: 'linkedin',
      address: 'fictional-owner-li',
      provider: 'unipile',
      credential_ref: 'env:UNIPILE_OWNER_LI',
      enabled: false,
      daily_limit: 25,
      version: 1,
      updated_at: now,
      availability: 'disabled',
      readiness: {
        connection_status: 'connected',
        account_ready: true,
        ready_for_delivery: false,
        credentials_configured: true,
        blockers: ['sender_disabled'],
        supported_actions: ['linkedin_message'],
        unsupported_actions: [
          {
            action: 'linkedin_newsletter_publish',
            reason: 'Unipile provides no API endpoint for native LinkedIn Newsletters.'
          }
        ],
        limits: {
          recommended_daily_actions_max: 100,
          // Verify console strips any hypothetical recipient allowlist field from details JSON
          approved_recipients: ['secret-test-recipient@should-never-display.invalid']
        }
      },
      unipile_account: {
        id: 'dddd0000-0000-0000-0000-000000000005',
        provider_account_id: 'acc_ready_li_1',
        provider_type: 'LINKEDIN',
        status: 'ok',
        provider_status: 'OK',
        capabilities: { verified_identity: 'fictional-owner-li' },
        last_error_code: null,
        last_error_detail: null,
        connected_at: now,
        reconnected_at: null,
        last_synced_at: now,
        disconnected_at: null
      },
      open_connect_sessions: 0
    }
  ];

  const state = {
    workspace_id: wsId,
    workspace: 'Comet V2 Console Test',
    actor_id: ownerId,
    actor: 'Workspace Owner',
    simulation: {
      mode: 'simulation',
      external_delivery: false,
      live_senders: 0,
      reply_ingestion: 'connected',
      worker_dispatch: 'active'
    },
    contacts: [
      {
        id: contactId,
        name: 'Priya Shah',
        email: 'priya@example.invalid',
        company: 'Juniper Works',
        notes: 'Fictional test contact for UI verification.',
        suppressed: false,
        version: 1,
        updated_at: now,
        topics: ['product notes'],
        subscriptions: [
          { topic: 'product notes', subscribed: true, evidence: 'Fictional opt-in', updated_at: now }
        ],
        addresses: { linkedin: 'fictional-priya' }
      }
    ],
    records: [],
    goals: [
      {
        id: 'eeee0000-0000-0000-0000-000000000001',
        actor_id: agentId,
        title: 'Verify restricted live test UX',
        notes: 'Fictional goal.',
        status: 'active',
        version: 1,
        updated_at: now,
        agent: 'Pilot Agent'
      }
    ],
    agents: [
      {
        id: agentId,
        name: 'Pilot Agent',
        enabled: true,
        can_write: true,
        can_publish: true,
        send_mode: 'review',
        last_active_at: now,
        pending_wakeups: 0,
        due_wakeups: 0,
        administered_by: [],
        administers: [],
        availability: 'external'
      }
    ],
    senders,
    audiences: [
      {
        id: audienceId,
        name: 'Fictional Test Cohort',
        version: 1,
        updated_at: now,
        contact_ids: [contactId]
      }
    ],
    campaigns: [
      {
        id: campaignId,
        audience_id: audienceId,
        name: 'V2 Live Test Campaign',
        brief: 'Mixed historic simulation and live test statuses.',
        status: 'active',
        version: 1,
        updated_at: now,
        owner_hold: false
      }
    ],
    plans: [
      {
        id: planPendingId,
        campaign_id: campaignId,
        audience_id: audienceId,
        contact_id: contactId,
        actor_id: agentId,
        agent: 'Pilot Agent',
        contact_version: 1,
        contact: {
          id: contactId,
          name: 'Priya Shah',
          email: 'priya@example.invalid',
          company: 'Juniper Works',
          notes: 'Fictional test contact.',
          version: 1,
          suppressed: false
        },
        audience_member_active: true,
        audience_name: 'Fictional Test Cohort',
        campaign_name: 'V2 Live Test Campaign',
        campaign_status: 'active',
        campaign_brief: 'Mixed historic simulation and live test statuses.',
        time_zone: 'UTC',
        window_start: '09:00',
        window_end: '17:00',
        weekdays: [1, 2, 3, 4, 5],
        stop_on: ['reply', 'opt_out', 'suppressed'],
        stop_at: null,
        status: 'active',
        approval: 'pending',
        version: 1,
        updated_at: now,
        owner_hold: false,
        touches: [
          {
            id: 'bbbb0000-0000-0000-0000-000000000099',
            channel: 'linkedin',
            sender_id: senderReadyId,
            recipient: 'fictional-priya',
            subject: '',
            body: 'Hello Priya, following up on our onboarding checklist.',
            due_at: '2031-05-01T12:00:00Z',
            delivery_id: null,
            delivery_status: null,
            delivery_reason: null,
            delivery_attempts: null,
            delivery_checking: false,
            delivery_resolved_at: null,
            hold: null
          }
        ],
        latest_decision: null,
        revision_feedback: null
      },
      {
        id: planMixedId,
        campaign_id: campaignId,
        audience_id: audienceId,
        contact_id: contactId,
        actor_id: agentId,
        agent: 'Pilot Agent',
        contact_version: 1,
        contact: {
          id: contactId,
          name: 'Priya Shah',
          email: 'priya@example.invalid',
          company: 'Juniper Works',
          notes: 'Fictional test contact.',
          version: 1,
          suppressed: false
        },
        audience_member_active: true,
        audience_name: 'Fictional Test Cohort',
        campaign_name: 'V2 Live Test Campaign',
        campaign_status: 'active',
        campaign_brief: 'Mixed historic simulation and live test statuses.',
        time_zone: 'UTC',
        window_start: '09:00',
        window_end: '17:00',
        weekdays: [1, 2, 3, 4, 5],
        stop_on: ['reply', 'opt_out', 'suppressed'],
        stop_at: null,
        status: 'active',
        approval: 'approved',
        version: 1,
        updated_at: now,
        owner_hold: false,
        touches: [
          {
            id: touchSimConf,
            channel: 'email',
            sender_id: senderSimId,
            recipient: 'priya@example.invalid',
            subject: 'Historic sim confirmed',
            body: 'Simulated touch body.',
            due_at: '2031-04-01T10:00:00Z',
            delivery_id: delSimConf,
            delivery_status: 'simulated',
            delivery_reason: null,
            delivery_attempts: 1,
            delivery_checking: false,
            delivery_resolved_at: null,
            hold: null
          },
          {
            id: touchSimAcc,
            channel: 'email',
            sender_id: senderSimId,
            recipient: 'priya@example.invalid',
            subject: 'Historic sim accepted',
            body: 'Simulated accepted touch body.',
            due_at: '2031-04-02T10:00:00Z',
            delivery_id: delSimAcc,
            delivery_status: 'simulated_accepted',
            delivery_reason: null,
            delivery_attempts: 1,
            delivery_checking: false,
            delivery_resolved_at: null,
            hold: null
          },
          {
            id: touchLiveAcc,
            channel: 'linkedin',
            sender_id: senderReadyId,
            recipient: 'fictional-priya',
            subject: '',
            body: 'Live accepted touch body.',
            due_at: '2031-04-03T10:00:00Z',
            delivery_id: delLiveAcc,
            delivery_status: 'accepted',
            delivery_reason: null,
            delivery_attempts: 1,
            delivery_checking: false,
            delivery_resolved_at: null,
            hold: null
          },
          {
            id: touchLiveDel,
            channel: 'linkedin',
            sender_id: senderReadyId,
            recipient: 'fictional-priya',
            subject: '',
            body: 'Live delivered touch body.',
            due_at: '2031-04-04T10:00:00Z',
            delivery_id: delLiveDel,
            delivery_status: 'delivered',
            delivery_reason: null,
            delivery_attempts: 1,
            delivery_checking: false,
            delivery_resolved_at: null,
            hold: null
          },
          {
            id: touchIssueId,
            channel: 'linkedin',
            sender_id: senderReadyId,
            recipient: 'fictional-priya',
            subject: '',
            body: 'Live unknown outcome touch.',
            due_at: '2031-04-05T10:00:00Z',
            delivery_id: delIssueId,
            delivery_status: 'unknown',
            delivery_reason: 'provider timeout',
            delivery_attempts: 1,
            delivery_checking: false,
            delivery_resolved_at: null,
            hold: null
          }
        ],
        latest_decision: null,
        revision_feedback: null
      }
    ],
    editions: [
      {
        id: editionPendingId,
        actor_id: agentId,
        agent: 'Pilot Agent',
        topic: 'product notes',
        subject: 'Pending V2 newsletter draft',
        body: 'Hello subscribers.',
        created_at: now,
        counts: { total: 1, pending: 1, simulated: 0, delivered: 0, accepted: 0, rejected: 0, cancelled: 0 },
        recipients: [
          {
            action_id: '88888888-8888-8888-8888-888888888890',
            contact_id: contactId,
            contact_name: 'Priya Shah',
            recipient: 'priya@example.invalid',
            status: 'pending',
            contact_version: 1,
            created_at: now,
            decided_at: null
          }
        ],
        revision_feedback: null
      },
      {
        id: editionLiveId,
        actor_id: agentId,
        agent: 'Pilot Agent',
        topic: 'product notes',
        subject: 'Mixed live/simulated edition',
        body: 'Live test newsletter body.',
        created_at: now,
        counts: { total: 2, pending: 0, simulated: 1, delivered: 1, accepted: 0, rejected: 0, cancelled: 0 },
        recipients: [
          {
            action_id: '88888888-8888-8888-8888-888888888891',
            contact_id: contactId,
            contact_name: 'Priya Shah',
            recipient: 'priya@example.invalid',
            status: 'delivered',
            contact_version: 1,
            created_at: now,
            decided_at: now
          },
          {
            action_id: '88888888-8888-8888-8888-888888888892',
            contact_id: contactId,
            contact_name: 'Priya Shah',
            recipient: 'priya@example.invalid',
            status: 'simulated',
            contact_version: 1,
            created_at: now,
            decided_at: now
          }
        ],
        revision_feedback: null
      }
    ],
    actions: [
      {
        id: actionPendingId,
        actor_id: agentId,
        agent: 'Pilot Agent',
        contact_id: contactId,
        contact_version: 1,
        contact: {
          id: contactId,
          name: 'Priya Shah',
          email: 'priya@example.invalid',
          company: 'Juniper Works',
          notes: 'Fictional test contact.',
          version: 1,
          suppressed: false
        },
        recipient: 'priya@example.invalid',
        subject: 'Pending one-off draft',
        body: 'Hi Priya, quick check-in.',
        status: 'pending',
        channel: 'email',
        sender_id: null,
        edition_id: null,
        topic: null,
        plan_id: null,
        plan_version: null,
        touch_id: null,
        source: 'one_off',
        created_at: now,
        decided_at: null,
        delivery_reason: null,
        delivery_attempts: null,
        delivery_checking: false,
        delivery_resolved_at: null,
        revision_feedback: null
      },
      {
        id: delSimConf,
        actor_id: agentId,
        agent: 'Pilot Agent',
        contact_id: contactId,
        contact_version: 1,
        contact: {
          id: contactId,
          name: 'Priya Shah',
          email: 'priya@example.invalid',
          company: 'Juniper Works',
          notes: '',
          version: 1,
          suppressed: false
        },
        recipient: 'priya@example.invalid',
        subject: 'Historic sim confirmed',
        body: 'Simulated touch body.',
        status: 'simulated',
        channel: 'email',
        sender_id: senderSimId,
        edition_id: null,
        topic: null,
        plan_id: planMixedId,
        plan_version: 1,
        touch_id: touchSimConf,
        source: 'campaign',
        created_at: now,
        decided_at: now,
        delivery_reason: null,
        delivery_attempts: 1,
        delivery_checking: false,
        delivery_resolved_at: null,
        revision_feedback: null
      },
      {
        id: delLiveAcc,
        actor_id: agentId,
        agent: 'Pilot Agent',
        contact_id: contactId,
        contact_version: 1,
        contact: {
          id: contactId,
          name: 'Priya Shah',
          email: 'priya@example.invalid',
          company: 'Juniper Works',
          notes: '',
          version: 1,
          suppressed: false
        },
        recipient: 'fictional-priya',
        subject: 'Live accepted message',
        body: 'Live accepted touch body.',
        status: 'accepted',
        channel: 'linkedin',
        sender_id: senderReadyId,
        edition_id: null,
        topic: null,
        plan_id: planMixedId,
        plan_version: 1,
        touch_id: touchLiveAcc,
        source: 'campaign',
        created_at: now,
        decided_at: now,
        delivery_reason: null,
        delivery_attempts: 1,
        delivery_checking: false,
        delivery_resolved_at: null,
        revision_feedback: null
      },
      {
        id: delLiveDel,
        actor_id: agentId,
        agent: 'Pilot Agent',
        contact_id: contactId,
        contact_version: 1,
        contact: {
          id: contactId,
          name: 'Priya Shah',
          email: 'priya@example.invalid',
          company: 'Juniper Works',
          notes: '',
          version: 1,
          suppressed: false
        },
        recipient: 'fictional-priya',
        subject: 'Live delivered message',
        body: 'Live delivered touch body.',
        status: 'delivered',
        channel: 'linkedin',
        sender_id: senderReadyId,
        edition_id: null,
        topic: null,
        plan_id: planMixedId,
        plan_version: 1,
        touch_id: touchLiveDel,
        source: 'campaign',
        created_at: now,
        decided_at: now,
        delivery_reason: null,
        delivery_attempts: 1,
        delivery_checking: false,
        delivery_resolved_at: null,
        revision_feedback: null
      }
    ],
    events: [
      {
        id: 105,
        kind: 'delivery.confirmed',
        contact_id: contactId,
        created_at: now,
        detail: { id: delLiveDel, status: 'delivered' },
        actor: 'Comet Worker',
        actor_id: ownerId,
        actor_human: false
      },
      {
        id: 104,
        kind: 'delivery.accepted',
        contact_id: contactId,
        created_at: now,
        detail: { id: delLiveAcc, status: 'accepted' },
        actor: 'Comet Worker',
        actor_id: ownerId,
        actor_human: false
      },
      {
        id: 103,
        kind: 'delivery.confirmed',
        contact_id: contactId,
        created_at: now,
        detail: { id: delSimConf, status: 'simulated' },
        actor: 'Comet Worker',
        actor_id: ownerId,
        actor_human: false
      },
      {
        id: 102,
        kind: 'delivery.accepted',
        contact_id: contactId,
        created_at: now,
        detail: { id: delSimAcc, status: 'simulated_accepted' },
        actor: 'Comet Worker',
        actor_id: ownerId,
        actor_human: false
      },
      {
        id: 101,
        kind: 'unipile.account_connected',
        contact_id: null,
        created_at: now,
        detail: { provider_type: 'LINKEDIN', status: 'ok' },
        actor: 'Workspace Owner',
        actor_id: ownerId,
        actor_human: true
      }
    ],
    prompts: [],
    wakeups: [],
    delivery_issues: [
      {
        id: touchIssueId,
        delivery_id: delIssueId,
        plan_id: planMixedId,
        campaign_id: campaignId,
        contact_id: contactId,
        contact: 'Priya Shah',
        channel: 'linkedin',
        recipient: 'fictional-priya',
        subject: 'Live unknown outcome touch',
        due_at: '2031-04-05T10:00:00Z',
        state: 'unknown',
        reason: 'provider timeout',
        since: now,
        attempts: 1,
        checking: false,
        later_touches: 0,
        recovery: {
          agent: 'delivery_check asks the provider again. It never sends.',
          owner: 'Say whether it arrived, or retry. A retry asks the provider first.'
        }
      }
    ]
  };

  return {
    state,
    ids: {
      senderSimId,
      senderLockedId,
      senderNoCredsId,
      senderNotReadyId,
      senderReadyId,
      planPendingId,
      planMixedId,
      actionPendingId,
      editionPendingId,
      editionLiveId,
      touchSimConf,
      touchSimAcc,
      touchLiveAcc,
      touchLiveDel,
      touchIssueId,
      delLiveAcc,
      delIssueId
    }
  };
}

function startMockConsoleServer(fixture) {
  const recordedCommands = [];
  const sessionsBySender = new Map();
  let serverPort = 0;

  function recomputeSimCounters() {
    const liveCount = fixture.state.senders.filter(s => s.provider === 'unipile' && s.enabled).length;
    fixture.state.simulation.live_senders = liveCount;
    if (fixture.state.simulation.mode === 'restricted') {
      fixture.state.simulation.external_delivery = liveCount > 0;
    }
  }

  const server = createServer((req, res) => {
    const url = new URL(req.url, 'http://127.0.0.1');
    const chunks = [];
    req.on('data', c => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      const body = raw ? JSON.parse(raw) : null;

      if (req.method === 'GET' && url.pathname === '/') {
        res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Content-Security-Policy': CSP_HEADER });
        res.end(INDEX_HTML);
        return;
      }
      if (req.method === 'GET' && url.pathname === '/app.js') {
        res.writeHead(200, { 'Content-Type': 'text/javascript; charset=utf-8', 'Content-Security-Policy': CSP_HEADER });
        res.end(APP_JS);
        return;
      }
      if (req.method === 'GET' && url.pathname === '/app.css') {
        res.writeHead(200, { 'Content-Type': 'text/css; charset=utf-8', 'Content-Security-Policy': CSP_HEADER });
        res.end(APP_CSS);
        return;
      }
      if (req.method === 'GET' && serveBrandAsset(url.pathname, res, { 'Content-Security-Policy': CSP_HEADER })) {
        return;
      }

      if (req.method === 'GET' && url.pathname === '/auth/config') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end(JSON.stringify({enabled: false, signed_in: false}));
      }
      if (req.headers.authorization !== 'Bearer ' + TOKEN) {
        res.writeHead(401, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ error: 'Unauthorized' }));
        return;
      }

      if (req.method === 'GET' && url.pathname === '/api/console/state') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(fixture.state));
        return;
      }

      if (req.method === 'POST' && url.pathname === '/api/command') {
        const { name, arguments: args } = body || {};
        recordedCommands.push({ name, args });

        if (name === 'unipile_account_list') {
          const accounts = fixture.state.senders
            .filter(s => s.provider === 'unipile')
            .map(s => ({ sender_id: s.id, account: s.unipile_account, readiness: s.readiness }));
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            accounts,
            external_delivery: fixture.state.simulation.external_delivery,
            live_senders: fixture.state.simulation.live_senders
          }));
          return;
        }

        if (name === 'unipile_account_get') {
          const s = fixture.state.senders.find(x => x.id === args.sender_id);
          if (!s) {
            res.writeHead(400, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ error: 'Sender not found' }));
            return;
          }
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            sender_id: s.id,
            credential_ref: s.credential_ref,
            account: s.unipile_account,
            readiness: s.readiness,
            recent_sessions: sessionsBySender.get(s.id) || []
          }));
          return;
        }

        if (name === 'sender_save') {
          if (args.id) {
            const s = fixture.state.senders.find(x => x.id === args.id);
            if (!s || s.version !== args.version) {
              res.writeHead(400, { 'Content-Type': 'application/json' });
              res.end(JSON.stringify({ error: 'Version conflict' }));
              return;
            }
            if (args.name !== undefined) s.name = args.name;
            if (args.address !== undefined) s.address = args.address;
            if (args.provider !== undefined) s.provider = args.provider;
            if (args.credential_ref !== undefined) s.credential_ref = args.credential_ref;
            if (args.daily_limit !== undefined) s.daily_limit = args.daily_limit;
            if (args.enabled !== undefined) s.enabled = args.enabled;
            s.version += 1;
            s.availability = !s.enabled ? 'disabled' : (s.provider === 'simulation' ? 'simulation_only' : 'live');
            if (s.provider === 'unipile' && s.readiness) {
              const blockers = (s.readiness.blockers || []).filter(b => b !== 'sender_disabled');
              if (!s.enabled && !blockers.includes('live_providers_disabled')) blockers.push('sender_disabled');
              s.readiness.blockers = blockers;
              s.readiness.ready_for_delivery = Boolean(
                s.enabled &&
                !blockers.includes('live_providers_disabled') &&
                s.readiness.credentials_configured &&
                s.readiness.account_ready
              );
            }
            recomputeSimCounters();
            res.writeHead(200, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify(s));
            return;
          } else {
            const id = uid();
            const isUni = args.provider === 'unipile';
            const allowedAlias = args.credential_ref === 'env:UNIPILE_NEW_MAIL';
            const row = {
              id,
              name: args.name,
              channel: args.channel,
              address: args.address,
              provider: args.provider || 'simulation',
              credential_ref: args.credential_ref || null,
              enabled: Boolean(args.enabled),
              daily_limit: args.daily_limit ?? 50,
              version: 1,
              updated_at: new Date().toISOString(),
              availability: !args.enabled ? 'disabled' : (isUni ? 'live' : 'simulation_only'),
              readiness: isUni
                ? {
                    connection_status: 'not_connected',
                    account_ready: false,
                    ready_for_delivery: false,
                    credentials_configured: allowedAlias,
                    blockers: [
                      ...(allowedAlias ? [] : ['credential_ref_not_allowlisted']),
                      'account_not_connected',
                      'sender_disabled'
                    ],
                    supported_actions: args.channel === 'email' ? ['email_send'] : ['linkedin_message'],
                    unsupported_actions: [],
                    limits: { provider_flavor: 'unverified' }
                  }
                : null,
              unipile_account: null,
              open_connect_sessions: 0
            };
            fixture.state.senders.push(row);
            recomputeSimCounters();
            res.writeHead(200, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify(row));
            return;
          }
        }

        if (name === 'unipile_account_import') {
          const s = fixture.state.senders.find(x => x.id === args.sender_id);
          if (!s || s.provider !== 'unipile' || s.enabled || s.unipile_account || !s.readiness?.credentials_configured) {
            res.writeHead(400, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ error: 'Sender is not eligible for unipile_account_import' }));
            return;
          }
          const importedAt = new Date().toISOString();
          s.unipile_account = {
            id: uid(),
            provider_account_id: 'acc_imported_v2_1',
            provider_type: s.channel === 'email' ? 'GOOGLE_OAUTH' : 'LINKEDIN',
            status: 'ok',
            provider_status: 'OK',
            capabilities: { verified_identity: s.address, imported: true },
            last_error_code: null,
            last_error_detail: null,
            connected_at: importedAt,
            reconnected_at: null,
            last_synced_at: importedAt,
            disconnected_at: null
          };
          s.readiness = {
            connection_status: 'connected',
            account_ready: true,
            ready_for_delivery: false,
            credentials_configured: true,
            blockers: ['sender_disabled'],
            supported_actions: s.channel === 'email' ? ['email_send'] : ['linkedin_message'],
            unsupported_actions: [],
            limits: { provider_flavor: 'google_oauth' }
          };
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            sender_id: s.id,
            status: 'ok',
            account: s.unipile_account,
            readiness: s.readiness
          }));
          return;
        }

        if (name === 'unipile_account_disconnect') {
          const s = fixture.state.senders.find(x => x.id === args.sender_id);
          if (!s || !s.unipile_account) {
            res.writeHead(400, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({ error: 'No bound account to disconnect' }));
            return;
          }
          const disconnectedAt = new Date().toISOString();
          s.enabled = false;
          s.availability = 'disabled';
          s.unipile_account.status = 'disconnected';
          s.unipile_account.disconnected_at = disconnectedAt;
          s.readiness = {
            ...s.readiness,
            connection_status: 'disconnected',
            account_ready: false,
            ready_for_delivery: false,
            blockers: ['account_disconnected', 'sender_disabled']
          };
          recomputeSimCounters();
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            sender_id: s.id,
            status: 'disconnected',
            revoke_remote: Boolean(args.revoke_remote),
            revoke_provider_session: Boolean(args.revoke_provider_session)
          }));
          return;
        }

        if (name === 'unipile_connect_start') {
          const s = fixture.state.senders.find(x => x.id === args.sender_id);
          const sessionId = uid();
          const expiresAt = new Date(Date.now() + 30 * 60 * 1000).toISOString();
          const sess = {
            id: sessionId,
            flow_type: 'create',
            created_at: new Date().toISOString(),
            expires_at: expiresAt,
            completed_at: null,
            cancelled_at: null,
            provider_account_id: null
          };
          sessionsBySender.set(s.id, [sess, ...(sessionsBySender.get(s.id) || [])]);
          s.open_connect_sessions = 1;
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            session_id: sessionId,
            sender_id: s.id,
            flow_type: 'create',
            url: `http://127.0.0.1:${serverPort}/hosted-v2-signin/create`,
            expires_at: expiresAt
          }));
          return;
        }

        if (name === 'delivery_check') {
          for (const p of fixture.state.plans) {
            const t = (p.touches || []).find(x => x.delivery_id === args.id);
            if (t) t.delivery_checking = true;
          }
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ id: args.id, checking: true }));
          return;
        }

        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ ok: true }));
        return;
      }

      res.writeHead(404, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: 'Not found' }));
    });
  });

  function completeNewHostedSession(senderId, providerAccountId) {
    const s = fixture.state.senders.find(x => x.id === senderId);
    const sessions = sessionsBySender.get(senderId) || [];
    if (sessions[0]) {
      sessions[0].completed_at = new Date().toISOString();
      sessions[0].provider_account_id = providerAccountId;
    }
    s.open_connect_sessions = 0;
    s.unipile_account = {
      id: uid(),
      provider_account_id: providerAccountId,
      provider_type: s.channel === 'email' ? 'GOOGLE_OAUTH' : 'LINKEDIN',
      status: 'ok',
      provider_status: 'OK',
      capabilities: { verified_identity: s.address },
      last_error_code: null,
      last_error_detail: null,
      connected_at: new Date().toISOString(),
      reconnected_at: null,
      last_synced_at: new Date().toISOString(),
      disconnected_at: null
    };
    s.readiness = {
      connection_status: 'connected',
      account_ready: true,
      ready_for_delivery: false,
      credentials_configured: true,
      blockers: ['sender_disabled'],
      supported_actions: s.channel === 'email' ? ['email_send'] : ['linkedin_message'],
      unsupported_actions: [],
      limits: {
        provider_flavor: 'google_oauth',
        approved_recipients: ['hidden-test@should-never-display.invalid']
      }
    };
  }

  return new Promise((resolvePromise, reject) => {
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      serverPort = server.address().port;
      resolvePromise({
        server,
        origin: `http://127.0.0.1:${serverPort}`,
        recordedCommands,
        completeNewHostedSession
      });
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

  async waitFor(expr, label = expr, timeoutMs = 10000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const val = await this.eval(expr);
      if (val) return val;
      await sleep(60);
    }
    const bodyText = await this.eval('document.body.innerText.slice(0, 1000)');
    throw new Error(`Timed out waiting for ${label}. Page text:\n${bodyText}`);
  }

  async setViewport(width, height, mobile = false) {
    await this.send('Emulation.setDeviceMetricsOverride', {
      width, height, deviceScaleFactor: mobile ? 2 : 1, mobile
    });
    await sleep(60);
  }

  async goto(url) {
    await this.send('Page.navigate', { url });
    await this.waitFor('document.readyState === "complete"', 'document ready');
    await sleep(100);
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

  async close() {
    try { this.ws.close(); } catch {}
    try { this.proc.kill('SIGTERM'); } catch {}
    await sleep(120);
    try { rmSync(this.userDataDir, { recursive: true, force: true }); } catch {}
  }
}

async function launchChrome() {
  const port = 19622 + Math.floor(Math.random() * 1000);
  const userDataDir = mkdtempSync(join(tmpdir(), 'comet-v2-chrome-'));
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

function assertNoMisleadingSimulationText(text, context) {
  const forbidden = [
    'Simulation only',
    'Real outreach is OFF',
    'Real outreach is off',
    'No live outreach will be sent',
    'No email will be sent',
    'live outreach stays locked off',
    'while simulation is active',
    'should-never-display.invalid'
  ];
  for (const phrase of forbidden) {
    assert.ok(
      !text.includes(phrase),
      `Misleading/forbidden text "${phrase}" found in ${context}:\n${text}`
    );
  }
}

async function run() {
  const fixture = makeFixtureState();
  const mock = await startMockConsoleServer(fixture);
  const browser = await launchChrome();

  try {
    await browser.setViewport(1280, 860, false);
    await browser.goto(mock.origin + '/');
    await browser.waitFor('!document.getElementById("entry").hidden', 'login visible');

    // 1. Default simulation mode regression checks
    const loginText = await browser.eval('document.getElementById("entry").innerText');
    assert.ok(loginText.includes('Simulation only'), 'Pre-login default stays Simulation only');

    await browser.type('#token', TOKEN);
    await browser.click('#login button[type="submit"]');
    await browser.waitFor('!document.getElementById("shell").hidden && !!document.querySelector(".top .sim")', 'shell loaded in simulation mode');

    const simTopText = await browser.eval('document.querySelector(".top .sim").innerText');
    assert.equal(simTopText.trim(), 'Simulation', 'Default simulation mode top badge stays Simulation');

    await browser.click('[data-do="nav:Settings"]');
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Real outreach is OFF (Simulation mode)")', 'Default simulation banner');
    const lockedSimCard = await browser.eval(`document.querySelector('[data-sender-id="${fixture.ids.senderLockedId}"]')?.innerText || ""`);
    assert.ok(lockedSimCard.includes('Delivery locked (live off)'), 'Default simulation keeps Delivery locked (live off)');
    assert.equal(await browser.eval('!!document.querySelector(\'[data-do^="unipileImport:"]\')'), false, 'Import existing hidden when simulation.unipile_v2 is false/absent');

    // Verify V1 disconnect modal keeps remote revoke checked by default when unipile_v2 is false/absent
    await browser.click(`[data-do="unipileDisconnect:${fixture.ids.senderLockedId}"]`);
    await browser.waitFor('!!document.getElementById("unipileDisconnectForm")', 'V1 disconnect modal open');
    const v1DisconnectDefaults = await browser.eval(`({
      revokeRemote: document.getElementById('uniRevokeRemote')?.checked,
      revokeSession: document.getElementById('uniRevokeSession')?.checked,
      revokeSessionDisabled: document.getElementById('uniRevokeSession')?.disabled
    })`);
    assert.deepEqual(v1DisconnectDefaults, { revokeRemote: true, revokeSession: true, revokeSessionDisabled: false }, 'V1 disconnect preserves default remote revoke checked');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'V1 disconnect modal closed');

    // 2. Switch server state to V2 restricted live TEST mode (mode='restricted', unipile_v2=true, external_delivery=false)
    fixture.state.simulation.mode = 'restricted';
    fixture.state.simulation.unipile_v2 = true;
    fixture.state.simulation.external_delivery = false;
    fixture.state.simulation.live_senders = 0;

    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.querySelector(".top .sim")?.innerText.includes("Restricted live test")', 'Top badge switches to Restricted live test');

    // Check Settings -> Accounts & Unipile banner
    const accountsBannerText = await browser.eval('document.querySelector("#main .notice.info")?.innerText || ""');
    assert.ok(accountsBannerText.includes('Unipile V2 live TEST mode is available (restricted)'), `Expected V2 live TEST banner, got:\n${accountsBannerText}`);
    assert.ok(accountsBannerText.includes('LinkedIn and email') && accountsBannerText.includes('approved test recipients'), 'Banner clarifies LinkedIn/email approved test recipients restriction');
    assertNoMisleadingSimulationText(accountsBannerText, 'Accounts & Unipile banner (restricted, 0 live)');

    // Check Workspace modal in restricted mode
    await browser.click('.top .sim');
    await browser.waitFor('document.getElementById("pop").open', 'Workspace dialog open');
    const wsModalText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(wsModalText.includes('Workspace & live test mode'), 'Workspace modal title updated');
    assert.ok(wsModalText.includes('V2 enabled'), 'Workspace modal reflects simulation.unipile_v2');
    assert.ok(wsModalText.includes('Restricted live test') && wsModalText.includes('approved test recipients'), 'Workspace modal shows restricted live test policy');
    assertNoMisleadingSimulationText(wsModalText, 'Workspace modal');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Workspace dialog closed');

    // Check Settings -> External clients & policy confirm modal in restricted mode
    await browser.click('[data-do="setTab:0"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Effective access")', 'External clients tab');
    const clientsText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(clientsText.includes('Autonomous (restricted)'), 'Send mode dropdown drops misleading Autonomous simulation label');
    assert.ok(clientsText.includes('approved test recipients'), 'Effective access clarifies restricted live test mode');
    assertNoMisleadingSimulationText(clientsText, 'External clients tab');

    await browser.click('[data-do="togglePerm:can_write"]');
    await browser.waitFor('document.getElementById("pop").open', 'Policy confirm modal open');
    const policyText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(policyText.includes('approved test recipients'), 'Policy confirm mentions restricted live test mode');
    assertNoMisleadingSimulationText(policyText, 'Policy confirm modal');
    await browser.click('[data-do="closeDialog"]');
    await browser.waitFor('!document.getElementById("pop").open', 'Policy confirm closed');

    // Check Inbox pending cards in restricted mode (action, edition, plan, delivery issue)
    await browser.click('[data-do="nav:Inbox"]');
    await browser.waitFor('document.querySelector("#main h1")?.textContent === "Inbox"', 'Inbox loaded');
    for (const key of [
      `action:${fixture.ids.actionPendingId}`,
      `edition:${fixture.ids.editionPendingId}`,
      `plan:${fixture.ids.planPendingId}`,
      `issue:${fixture.ids.touchIssueId}`
    ]) {
      const exp = await browser.eval(`document.querySelector('[data-do="toggleCard:${key}"]')?.getAttribute('aria-expanded')`);
      if (exp !== 'true') await browser.click(`[data-do="toggleCard:${key}"]`);
      const cardText = await browser.eval('document.querySelector(".card.open")?.innerText || ""');
      if (key.startsWith('action:') || key.startsWith('edition:')) {
        assert.ok(cardText.includes('Simulation only. No email will be sent.'), `Inbox card ${key} clearly indicates simulated approval`);
      } else {
        assert.ok(cardText.includes('Restricted live test mode'), `Inbox card ${key} shows Restricted live test mode`);
        assertNoMisleadingSimulationText(cardText, `Inbox card ${key}`);
      }
    }

    // Check Delivery Resolve dialog for live Unipile issue
    await browser.click(`[data-do="openDeliveryResolve:${fixture.ids.delIssueId}:retry"]`);
    await browser.waitFor('document.getElementById("pop").open', 'Delivery resolve retry modal');
    const resolveRetryText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(resolveRetryText.includes('approved test recipients'), 'Live delivery retry dialog mentions approved test recipients');
    assertNoMisleadingSimulationText(resolveRetryText, 'Delivery resolve retry modal');
    await browser.click('[data-do="closeDialog"]');

    // Check Edition approve confirmation modal
    const edExp = await browser.eval(`document.querySelector('[data-do="toggleCard:edition:${fixture.ids.editionPendingId}"]')?.getAttribute('aria-expanded')`);
    if (edExp !== 'true') await browser.click(`[data-do="toggleCard:edition:${fixture.ids.editionPendingId}"]`);
    await browser.click(`[data-do="approveEdition:${fixture.ids.editionPendingId}"]`);
    await browser.waitFor('document.getElementById("pop").open', 'Edition confirm modal');
    const edConfirmText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(edConfirmText.includes('simulated copy') && edConfirmText.includes('No external email will be sent'), 'Edition approval explicitly identifies simulation even with live campaign delivery');
    await browser.click('[data-do="closeDialog"]');

    // 3. Per-sender readiness gating for enabling Unipile accounts
    await browser.click('[data-do="nav:Settings"]');
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor(`!!document.querySelector('[data-sender-id="${fixture.ids.senderReadyId}"]')`, 'Unipile senders rendered');

    for (const blockedId of [fixture.ids.senderLockedId, fixture.ids.senderNoCredsId, fixture.ids.senderNotReadyId]) {
      const hasEnableBtn = await browser.eval(`!!document.querySelector('[data-do="unipileEnable:${blockedId}"]')`);
      assert.equal(hasEnableBtn, false, `Blocked sender ${blockedId} must NOT show Enable for live test button`);

      await browser.click(`[data-do="editSender:${blockedId}"]`);
      await browser.waitFor('!!document.getElementById("senderForm")', `Edit modal for blocked sender ${blockedId}`);
      const isDisabled = await browser.eval('document.getElementById("senderEnabled").disabled && !document.getElementById("senderEnabled").checked');
      assert.equal(isDisabled, true, `Blocked sender ${blockedId} must keep Enable checkbox disabled & unchecked`);
      await browser.click('[data-do="closeDialog"]');
      await browser.waitFor('!document.getElementById("pop").open', 'Edit modal closed');
    }

    // Verified ready sender (no live_providers_disabled, credentials_configured=true, account_ready=true) CAN be enabled!
    const readyCardText = await browser.eval(`document.querySelector('[data-sender-id="${fixture.ids.senderReadyId}"]')?.innerText || ""`);
    assert.ok(readyCardText.includes('Ready to enable (live test)'), 'Ready Unipile sender displays Ready to enable (live test) chip');
    assert.ok(!readyCardText.includes('Delivery locked (live off)'), 'Ready Unipile sender must NOT display Delivery locked (live off)');

    // Open Readiness & details modal: verify restricted scope note and NO leaked recipient allowlist data!
    await browser.click(`[data-do="unipileInspect:${fixture.ids.senderReadyId}"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Restricted live TEST scope")', 'Readiness modal with restricted scope');
    const inspectText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(inspectText.includes('enable sender to activate restricted live test'), 'Readiness modal explains next step');
    assert.ok(!inspectText.includes('should-never-display.invalid'), 'Readiness modal must never expose actual recipient allowlist data');
    await browser.click('[data-do="closeDialog"]');

    // Enable via card button -> confirmation dialog -> explicit sender_save { id, version, enabled: true }
    mock.recordedCommands.length = 0;
    await browser.click(`[data-do="unipileEnable:${fixture.ids.senderReadyId}"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Enable Unipile sender for live test?")', 'Enable confirmation modal');
    const enableModalText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(enableModalText.includes('approved test recipients') && enableModalText.includes('sender_save'), 'Enable confirmation modal explains scope & explicit sender_save');
    await browser.click(`[data-do="confirmUnipileToggle:${fixture.ids.senderReadyId}:1:true"]`);
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector(".top .sim")?.innerText.includes("Live test (restricted)")`, 'Enabled live sender updated top pill');

    const enableCmd = mock.recordedCommands.find(c => c.name === 'sender_save');
    assert.deepEqual(enableCmd?.args, { id: fixture.ids.senderReadyId, version: 1, enabled: true }, 'Enable sends exact sender_save with enabled:true and untouched identity');

    const enabledCardText = await browser.eval(`document.querySelector('[data-sender-id="${fixture.ids.senderReadyId}"]')?.innerText || ""`);
    assert.ok(enabledCardText.includes('Live test (restricted)') && enabledCardText.includes('Live test ready (restricted)'), 'Enabled card shows Live test (restricted) & Live test ready (restricted)');
    assert.ok(await browser.eval(`!!document.querySelector('[data-do="unipileDisable:${fixture.ids.senderReadyId}"]')`), 'Enabled card shows Disable sender button');

    // Editing address while keeping enabled checked must be refused
    await browser.click(`[data-do="editSender:${fixture.ids.senderReadyId}"]`);
    await browser.waitFor('!!document.getElementById("senderForm")', 'Edit enabled sender modal');
    await browser.type('#senderForm input[name="address"]', 'changed-identity-handle');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('document.getElementById("formError")?.textContent.includes("Save sender identity or credential changes while disabled first")', 'Identity change refused while enabled');
    await browser.click('[data-do="closeDialog"]');

    // Disable via card button -> confirmation dialog -> explicit sender_save { id, version, enabled: false }
    mock.recordedCommands.length = 0;
    await browser.click(`[data-do="unipileDisable:${fixture.ids.senderReadyId}"]`);
    await browser.waitFor('document.getElementById("pop").open && document.getElementById("pop").innerText.includes("Disable Unipile sender?")', 'Disable confirmation modal');
    await browser.click(`[data-do="confirmUnipileToggle:${fixture.ids.senderReadyId}:2:false"]`);
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector(".top .sim")?.innerText.includes("Restricted live test")`, 'Disabled sender reverted top pill to Restricted live test');
    const disableCmd = mock.recordedCommands.find(c => c.name === 'sender_save');
    assert.deepEqual(disableCmd?.args, { id: fixture.ids.senderReadyId, version: 2, enabled: false }, 'Disable sends exact sender_save with enabled:false and untouched identity');

    // Re-enable via Edit modal checkbox -> explicit sender_save { id, version, enabled: true }
    mock.recordedCommands.length = 0;
    await browser.click(`[data-do="editSender:${fixture.ids.senderReadyId}"]`);
    await browser.waitFor('!!document.getElementById("senderForm")', 'Edit modal to re-enable');
    const editCanCheck = await browser.eval('!document.getElementById("senderEnabled").disabled && !document.getElementById("senderEnabled").checked');
    assert.equal(editCanCheck, true, 'Verified ready Unipile sender checkbox is enabled in Edit modal');
    await browser.eval('(document.getElementById("senderEnabled").checked = true)');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector(".top .sim")?.innerText.includes("Live test (restricted)")`, 'Re-enabled via Edit modal');
    const reenableCmd = mock.recordedCommands.find(c => c.name === 'sender_save');
    assert.deepEqual(reenableCmd?.args, { id: fixture.ids.senderReadyId, version: 3, enabled: true }, 'Edit modal re-enable sends exact sender_save with enabled:true');

    // 4. Sign-in flow for a brand-new Unipile account + Hosted Auth UI
    mock.recordedCommands.length = 0;
    await browser.click('[data-do="newSender"]');
    await browser.waitFor('!!document.getElementById("senderForm")', 'Add new sender modal');
    await browser.type('#senderForm input[name="name"]', 'New Owner Email V2');
    await browser.type('#senderProvider', 'unipile');
    const newEnabledLocked = await browser.eval('document.getElementById("senderEnabled").disabled && !document.getElementById("senderEnabled").checked');
    assert.equal(newEnabledLocked, true, 'New Unipile sender must be saved disabled first');
    const newHint = await browser.eval('document.getElementById("senderHint").innerText');
    assert.ok(newHint.includes('Import existing') && newHint.includes('approved LinkedIn/email test recipients'), 'New Unipile sender hint explains import & restriction');
    assertNoMisleadingSimulationText(newHint, 'New Unipile sender hint');

    await browser.type('#senderForm input[name="address"]', 'owner-new@example.invalid');
    await browser.type('#senderForm input[name="credential_ref"]', 'env:UNIPILE_NEW_MAIL');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("New Owner Email V2")', 'New Unipile sender card rendered');

    const newCreateCmd = mock.recordedCommands.find(c => c.name === 'sender_save');
    assert.equal(newCreateCmd?.args.enabled, false, 'New Unipile sender created with enabled:false');

    const newSenderId = await browser.eval(`(() => {
      for (const el of document.querySelectorAll('.sender-card[data-sender-id]')) {
        if (el.innerText.includes('New Owner Email V2')) return el.dataset.senderId;
      }
      return '';
    })()`);
    assert.ok(newSenderId, 'Located newly created Unipile sender card');

    assert.equal(await browser.eval(`!!document.querySelector('[data-do="unipileConnect:${newSenderId}"]')`), false, 'Hosted sign-in unavailable for shared accounts');
    assert.equal(await browser.eval(`!!document.querySelector('[data-do="unipileImport:${newSenderId}"]')`), true, 'Use scoped import');
    assert.equal(await browser.eval(`!!document.querySelector('[data-do="unipileImport:${fixture.ids.senderReadyId}"]')`), false, 'Already-bound sender must not show Import existing');

    // Create an unallowlisted new Unipile sender: Import existing must be disabled until credentials are configured.
    await browser.click('[data-do="newSender"]');
    await browser.waitFor('!!document.getElementById("senderForm")', 'Add unallowlisted Unipile sender modal');
    await browser.type('#senderForm input[name="name"]', 'Unallowlisted Import Target');
    await browser.type('#senderProvider', 'unipile');
    await browser.type('#senderForm input[name="address"]', 'unlisted-import@example.invalid');
    await browser.type('#senderForm input[name="credential_ref"]', 'env:UNIPILE_UNLISTED_IMPORT');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Unallowlisted Import Target")', 'Unallowlisted import sender rendered');
    const unlistedImportId = await browser.eval(`(() => {
      for (const el of document.querySelectorAll('.sender-card[data-sender-id]')) {
        if (el.innerText.includes('Unallowlisted Import Target')) return el.dataset.senderId;
      }
      return '';
    })()`);
    assert.ok(unlistedImportId, 'Located unallowlisted import sender');
    const unlistedImportDisabled = await browser.eval(`Boolean(document.querySelector('[data-do="unipileImport:${unlistedImportId}"]')?.disabled)`);
    assert.equal(unlistedImportDisabled, true, 'Import existing must be disabled when credentials are not configured');

    // Create a fresh allowlisted Unipile sender with no previous binding -> Import existing enabled!
    await browser.click('[data-do="newSender"]');
    await browser.waitFor('!!document.getElementById("senderForm")', 'Add importable Unipile sender modal');
    await browser.type('#senderForm input[name="name"]', 'Shared V2 Mail Import');
    await browser.type('#senderProvider', 'unipile');
    await browser.type('#senderForm input[name="address"]', 'shared-v2@example.invalid');
    await browser.type('#senderForm input[name="credential_ref"]', 'env:UNIPILE_NEW_MAIL');
    await browser.click('#senderForm button[type="submit"]');
    await browser.waitFor('!document.getElementById("pop").open && document.getElementById("main").innerText.includes("Shared V2 Mail Import")', 'Importable sender rendered');
    const importSenderId = await browser.eval(`(() => {
      for (const el of document.querySelectorAll('.sender-card[data-sender-id]')) {
        if (el.innerText.includes('Shared V2 Mail Import')) return el.dataset.senderId;
      }
      return '';
    })()`);
    assert.ok(importSenderId, 'Located importable sender');
    const importBtnState = await browser.eval(`(() => {
      const btn = document.querySelector('[data-do="unipileImport:${importSenderId}"]');
      return { exists: Boolean(btn), disabled: Boolean(btn?.disabled), text: btn?.innerText || '' };
    })()`);
    assert.deepEqual(importBtnState, { exists: true, disabled: false, text: 'Import existing' }, 'Eligible V2 sender exposes enabled Import existing button');

    // Execute Import existing -> sends exact unipile_account_import { sender_id }
    mock.recordedCommands.length = 0;
    await browser.click(`[data-do="unipileImport:${importSenderId}"]`);
    await browser.waitFor('!!document.getElementById("unipileImportForm")', 'Import existing confirmation modal');
    const importModalText = await browser.eval('document.getElementById("unipileImportForm").innerText');
    assert.ok(importModalText.includes('shared-v2@example.invalid') && importModalText.includes('local disconnect only'), 'Import modal shows expected address & local disconnect note');
    assertNoMisleadingSimulationText(importModalText, 'Import existing modal');
    await browser.click('#unipileImportForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && !!document.querySelector('[data-do="unipileEnable:${importSenderId}"]')`, 'Imported account bound and ready to enable');
    const importCmd = mock.recordedCommands.find(c => c.name === 'unipile_account_import');
    assert.deepEqual(importCmd?.args, { sender_id: importSenderId }, 'Import existing calls unipile_account_import with { sender_id }');
    assert.equal(await browser.eval(`!!document.querySelector('[data-do="unipileImport:${importSenderId}"]')`), false, 'Import existing disappears once bound');

    // Disconnect shared V2 account: MUST default to local disconnect only (no remote revoke)!
    mock.recordedCommands.length = 0;
    await browser.click(`[data-do="unipileDisconnect:${importSenderId}"]`);
    await browser.waitFor('!!document.getElementById("unipileDisconnectForm")', 'Shared V2 disconnect modal open');
    const v2DisconnectDefaults = await browser.eval(`({
      revokeRemote: document.getElementById('uniRevokeRemote')?.checked,
      revokeSession: document.getElementById('uniRevokeSession')?.checked,
      revokeSessionDisabled: document.getElementById('uniRevokeSession')?.disabled,
      submitText: document.querySelector('#unipileDisconnectForm button[type="submit"]')?.innerText || '',
      text: document.getElementById('unipileDisconnectForm')?.innerText || ''
    })`);
    assert.equal(v2DisconnectDefaults.revokeRemote, false, 'Shared V2 account disconnect MUST default revoke_remote=false');
    assert.equal(v2DisconnectDefaults.revokeSession, false, 'Shared V2 account disconnect MUST default revoke_provider_session=false');
    assert.equal(v2DisconnectDefaults.revokeSessionDisabled, true, 'Shared V2 account disconnect MUST disable revoke_provider_session while revoke_remote is unchecked');
    assert.equal(v2DisconnectDefaults.submitText, 'Disconnect locally', 'Shared V2 disconnect CTA says Disconnect locally');
    assert.ok(v2DisconnectDefaults.text.includes('Local disconnect only'), 'Shared V2 disconnect explains local disconnect only default');

    await browser.click('#unipileDisconnectForm button[type="submit"]');
    await browser.waitFor(`!document.getElementById("pop").open && document.querySelector('[data-sender-id="${importSenderId}"]')?.innerText.includes("Disconnected")`, 'Shared V2 account disconnected locally');
    const disconnectCmd = mock.recordedCommands.find(c => c.name === 'unipile_account_disconnect');
    assert.deepEqual(disconnectCmd?.args, {
      sender_id: importSenderId,
      revoke_remote: false,
      revoke_provider_session: false
    }, 'Default V2 disconnect sends revoke_remote:false and revoke_provider_session:false');

    // Shared V2 accounts support local disconnect and re-import.
    assert.equal(
      await browser.eval(`!!document.querySelector('[data-do="unipileImport:${importSenderId}"]')`),
      true,
      'A disconnected sender can import the same scoped account again'
    );

    // 5. Historic simulation vs live accepted/delivered statuses across Campaigns, People, Newsletters & Activity
    await browser.click('[data-do="nav:Campaigns"]');
    await browser.waitFor(`!!document.querySelector('[data-plan-id="${fixture.ids.planMixedId}"]')`, 'Mixed plan card visible');
    const mixedInfo = await browser.eval(`(() => {
      const card = document.querySelector('[data-plan-id="${fixture.ids.planMixedId}"]');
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
    assert.ok(mixedInfo.text.includes('2/5 delivered (1 live)'), `Expected 2/5 delivered (1 live), got:\n${mixedInfo.text}`);
    assert.ok(mixedInfo.text.includes('3 unconfirmed'), 'Expected 3 unconfirmed (simulated_accepted + accepted + unknown)');

    const byId = Object.fromEntries(mixedInfo.touches.map(t => [t.id, t]));
    assert.ok(byId[fixture.ids.touchSimConf].text.includes('Simulated (confirmed)') && byId[fixture.ids.touchSimConf].goodChips === 1, 'Historic simulated confirmed is green Simulated (confirmed)');
    assert.ok(byId[fixture.ids.touchSimAcc].text.includes('Simulated · Accepted (unconfirmed)') && byId[fixture.ids.touchSimAcc].goodChips === 0, 'Historic simulated_accepted has 0 green chips');
    assert.ok(byId[fixture.ids.touchLiveAcc].text.includes('Live accepted (unconfirmed)') && byId[fixture.ids.touchLiveAcc].text.includes('Check status') && byId[fixture.ids.touchLiveAcc].goodChips === 0, 'Live accepted has 0 green chips and shows Check status');
    assert.ok(byId[fixture.ids.touchLiveDel].text.includes('Delivered (live)') && byId[fixture.ids.touchLiveDel].goodChips === 1, 'Live delivered is green Delivered (live)');

    // Click Check status on live accepted touch
    mock.recordedCommands.length = 0;
    await browser.click(`[data-do="deliveryCheck:${fixture.ids.delLiveAcc}"]`);
    await browser.waitFor(
      `document.querySelector('[data-touch-id="${fixture.ids.touchLiveAcc}"]')?.textContent.includes("Checking provider confirmation")`,
      'Live accepted Check status triggered delivery_check'
    );
    assert.equal(mock.recordedCommands.some(c => c.name === 'delivery_check' && c.args.id === fixture.ids.delLiveAcc), true, 'delivery_check called for live accepted touch');

    // Inbox History tab: verify mixed live/simulated edition does NOT claim No real email was sent
    await browser.click('[data-do="nav:Inbox"]');
    await browser.click('[data-do="scope:1"]');
    await browser.waitFor(`!!document.querySelector('[data-do="toggleCard:edition:${fixture.ids.editionLiveId}"]')`, 'History shows mixed live/simulated edition');
    await browser.click(`[data-do="toggleCard:edition:${fixture.ids.editionLiveId}"]`);
    const liveEdHistoryText = await browser.eval('document.querySelector(".card.open")?.innerText || ""');
    assert.ok(liveEdHistoryText.includes('1 live delivered') && liveEdHistoryText.includes('1 simulated'), 'Inbox History edition separates live delivered and simulated counts');
    assert.ok(!liveEdHistoryText.includes('No real email was sent'), 'Inbox History live edition must not claim No real email was sent');

    // Newsletters tab: verify mixed live/simulated edition separates live delivered and simulated counts
    await browser.click('[data-do="nav:Campaigns"]');
    await browser.click('[data-do="campTab:1"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Mixed live/simulated edition")', 'Newsletters tab rendered');
    const newsText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(newsText.includes('1 live delivered') && newsText.includes('1 simulated'), 'Newsletter edition separates live delivered and simulated counts');

    // People screen: verify historic simulated vs live accepted/delivered chips
    await browser.click('[data-do="nav:People"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Conversations & messages")', 'People profile loaded');
    const peopleText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(peopleText.includes('Delivered (live)') && peopleText.includes('Live accepted (unconfirmed)') && peopleText.includes('Simulated'), 'People conversations distinguish live delivered, live accepted, and historic simulated');

    // Activity screen: verify historic simulation vs live delivery events
    await browser.click('[data-do="nav:Activity"]');
    await browser.waitFor('document.getElementById("main").innerText.includes("Live delivery confirmed")', 'Activity shows live delivery events');
    const activityText = await browser.eval('document.getElementById("main").innerText');
    assert.ok(activityText.includes('Live provider accepted touch') && activityText.includes('Live delivery confirmed'), 'Activity distinguishes live accepted and live confirmed events');
    assert.ok(activityText.includes('Simulation recorded') && activityText.includes('Simulated accepted'), 'Activity preserves historic simulation descriptions');
    assert.ok(!activityText.includes('Live outreach stays locked off'), 'Connected Unipile event does not claim live outreach locked off in live test mode');

    // 6. Alternate backend mode shape: external_delivery=true with mode='live_capable'
    fixture.state.simulation.mode = 'live_capable';
    fixture.state.simulation.external_delivery = true;
    await browser.click('[data-do="refreshNow"]');
    await browser.waitFor('document.querySelector(".top .sim")?.innerText.includes("Live test mode")', 'external_delivery=true with live_capable mode shows Live test mode');

    // 7. Mobile viewport (390x844) QA in restricted live test mode: zero horizontal overflow
    fixture.state.simulation.mode = 'restricted';
    fixture.state.simulation.external_delivery = true;
    await browser.setViewport(390, 844, true);
    await browser.click('[data-do="refreshNow"]');
    for (const navTarget of ['Inbox', 'Campaigns']) {
      await browser.click(`#phone [data-do="nav:${navTarget}"]`);
      await browser.waitFor(`document.querySelector("#main h1")?.textContent === ${JSON.stringify(navTarget)}`, `mobile ${navTarget}`);
      const overflow = await browser.eval('document.documentElement.scrollWidth > document.documentElement.clientWidth');
      assert.equal(overflow, false, `Mobile ${navTarget} must have zero horizontal overflow in restricted live test mode`);
    }
    await browser.click('#phone [data-do="more"]');
    await browser.waitFor('document.getElementById("pop").open', 'mobile More modal');
    const moreText = await browser.eval('document.getElementById("pop").innerText');
    assert.ok(moreText.includes('Workspace & live test mode'), 'Mobile More menu uses live test mode label');
    await browser.click('#pop [data-do="nav:Settings"]');
    await browser.click('[data-do="setTab:1"]');
    await browser.waitFor(`!!document.querySelector('[data-sender-id="${fixture.ids.senderReadyId}"]')`, 'mobile Settings Accounts & Unipile');
    const mobileSetOverflow = await browser.eval('document.documentElement.scrollWidth > document.documentElement.clientWidth');
    assert.equal(mobileSetOverflow, false, 'Mobile Settings Accounts & Unipile must have zero horizontal overflow');

    assert.deepEqual(browser.errors, [], `Uncaught browser errors: ${browser.errors.join('; ')}`);
    console.log('ALL V2 LIVE TEST CONSOLE BROWSER CHECKS PASSED');
  } finally {
    await browser.close();
    mock.server.closeAllConnections?.();
    await new Promise(resolve => mock.server.close(resolve));
  }
}

run().catch(err => {
  console.error('V2 LIVE TEST CONSOLE E2E FAILED:', err);
  process.exit(1);
});
