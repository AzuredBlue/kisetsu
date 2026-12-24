// The service notifications are also sent to. What is typed is part of the Settings page's form; the server never sends
// a saved address or token back, so their fields start blank and a blank one keeps what is saved.
import { html, useState } from '../ui.js';
import { apiFetch } from '../api.js';
import { localDateTime } from '../format.js';
import { Select } from '../m3/Menu.js';

const SERVICES = [['off', 'Nothing'], ['ntfy', 'ntfy'], ['telegram', 'Telegram'], ['discord', 'Discord'], ['webhook', 'Webhook']];
const ADDRESS = {
  ntfy: ['Topic address', 'https://ntfy.sh/my-secret-topic', 'Subscribe to the same topic in the ntfy app. Anyone who knows its name can read it, so make it hard to guess.'],
  discord: ['Webhook URL', 'https://discord.com/api/webhooks/…', "In Discord: the channel's settings, Integrations, Webhooks."],
  webhook: ['Address', 'https://…', 'Gets a JSON POST with title, message and image.'],
};
const FIELDS = ['push_service', 'push_address', 'push_token', 'push_chat'];

function lastSent(last) {
  if (!last) return null;
  return last.error
    ? html`<p class="field-hint test-bad">The last one was not sent: ${last.error}</p>`
    : html`<p class="field-hint">Last one sent ${localDateTime(last.at)}.</p>`;
}

export function SendTo({ form, data }) {
  const [status, setStatus] = useState({ state: '', text: '', typed: '' });
  const service = form.value('push_service');
  const saved = service === data.push_service;
  const values = Object.fromEntries(FIELDS.map(key => [key, form.value(key)]));
  // A result holds only for what it was tested with.
  const typed = JSON.stringify(values);
  const choose = (next) => {
    form.set('push_service', next);
    form.set('push_address', '');
    form.set('push_token', '');
    form.set('push_chat', next === data.push_service ? data.push_chat : '');
  };
  const test = async () => {
    setStatus({ state: 'wait', text: 'Sending…', typed });
    try {
      await apiFetch('/api/settings/test-push', { method: 'POST', json: values, quiet: true });
      setStatus({ state: 'ok', text: 'Sent', typed });
    } catch (err) { setStatus({ state: 'bad', text: err.message, typed }); }
  };
  const findChat = async () => {
    setStatus({ state: 'wait', text: 'Looking…', typed });
    try {
      const chat = await apiFetch('/api/settings/find-chat', { method: 'POST', json: { push_token: values.push_token }, quiet: true });
      form.set('push_chat', chat.id);
      setStatus({ state: 'ok', text: `Found ${chat.name}`, typed: JSON.stringify({ ...values, push_chat: chat.id }) });
    } catch (err) { setStatus({ state: 'bad', text: err.message, typed }); }
  };
  const [name, example, hint] = ADDRESS[service] || [];
  return html`<div class="set-row">
    <div class="set-text">
      <div class="set-name">Send to</div>
      <p class="field-hint">Get the same notifications on your phone or anywhere else.</p>
    </div>
    <div class="set-stack">
      <div><label class="field-label" for="set-push">Service</label><${Select} id="set-push" value=${service} options=${SERVICES} onChange=${choose} /></div>
      ${name ? html`<div><label class="field-label" for="set-push-address">${name}</label><input id="set-push-address" class="field" autocomplete="off" placeholder=${saved ? 'Saved' : example} ...${form.bind('push_address')} /></div>` : null}
      ${service === 'ntfy' ? html`<div><label class="field-label" for="set-push-token">Access token (optional)</label><input id="set-push-token" class="field" type="password" autocomplete="new-password" placeholder=${saved && data.push_token_set ? 'Saved' : 'Only if your server asks for one'} ...${form.bind('push_token')} /></div>` : null}
      ${service === 'telegram' ? html`<div class="set-pair">
        <div><label class="field-label" for="set-push-token">Bot token</label><input id="set-push-token" class="field" type="password" autocomplete="new-password" placeholder=${saved ? 'Saved' : 'From @BotFather'} ...${form.bind('push_token')} /></div>
        <div><label class="field-label" for="set-push-chat">Chat ID</label><input id="set-push-chat" class="field" placeholder=" " ...${form.bind('push_chat')} /></div>
      </div>` : null}
      ${service === 'telegram' ? html`<p class="field-hint">Create a bot with @BotFather, send it any message, then press Find my chat.</p>` : hint ? html`<p class="field-hint">${hint}</p>` : null}
      ${service !== 'off' ? html`<div class="row">
        ${service === 'telegram' ? html`<button type="button" class="btn sm" onClick=${findChat} disabled=${status.state === 'wait'}>Find my chat</button>` : null}
        <button type="button" class="btn sm" onClick=${test} disabled=${status.state === 'wait'}>Send test</button>
        ${status.typed === typed ? html`<span class=${`test-${status.state}`}>${status.text}</span>` : null}
      </div>` : null}
      ${service !== 'off' && saved ? lastSent(data.push_last) : null}
    </div>
  </div>`;
}
