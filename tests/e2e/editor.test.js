// Editor defaults regression test (run: node --test editor.test.js).
const test = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

function createField(initial = '') {
  return {
    value: initial,
    checked: false,
    placeholder: '',
    hidden: false,
    options: [],
    append() {},
    focus() {},
    select() {},
    removeAttribute() {},
    setAttribute() {},
  };
}

function createEditorDom() {
  const fields = {
    name: createField(),
    group: createField(),
    protocol: createField('ssh'),
    hostname: createField(),
    port: createField(),
    username: createField(),
    password: createField(),
    'private-key': createField(),
    passphrase: createField(),
    'host-key': createField(),
    'login-success-regex': createField(),
    'login-failure-regex': createField(),
    domain: createField(),
    security: createField('nla'),
    'ignore-cert': createField(),
    'server-cert-sha256': createField(),
    'clear-secrets': createField(),
    'character-encoding': createField(),
    'font-size': createField(),
    'color-scheme': createField(),
    scrollback: createField(),
    backspace: createField(),
    command: createField(),
    'server-alive-interval': createField(),
    locale: createField(),
    'enable-wallpaper': createField(),
    'enable-font-smoothing': createField(),
    'enable-full-window-drag': createField(),
    'enable-desktop-composition': createField(),
    'enable-menu-animations': createField(),
    'client-name': createField(),
    'color-depth': createField(),
    'swap-red-blue': createField(),
    'clipboard-encoding': createField(),
    timeout: createField(),
    'read-only': createField(),
    'disable-copy': createField(),
    'disable-paste': createField(),
  };

  const form = {
    elements: fields,
    reset() {
      for (const field of Object.values(fields)) {
        field.value = '';
        field.checked = false;
      }
      fields.protocol.value = 'ssh';
      fields.security.value = 'nla';
    },
    querySelector() {
      return null;
    },
    querySelectorAll() {
      return [];
    },
  };

  const node = () => ({
    hidden: false,
    disabled: false,
    placeholder: '',
    textContent: '',
    replaceChildren() {},
    addEventListener() {},
    showModal() {},
    querySelector() {
      return null;
    },
  });

  const nodes = new Map([
    ['connection-form', form],
    ['connection-editor', node()],
    ['editor-title', node()],
    ['editor-error', node()],
    ['editor-group-options', node()],
    ['duplicate-connection', node()],
    ['f-port', node()],
    ['hint-password', node()],
    ['hint-private-key', node()],
    ['clear-secrets-row', node()],
    ['options-summary', node()],
    ['collapse-options', node()],
    ['editor-identity-section', node()],
    ['editor-identity-probe', node()],
    ['error-name', node()],
    ['error-group', node()],
    ['error-protocol', node()],
    ['error-port', node()],
    ['error-hostname', node()],
    ['error-server-cert-sha256', node()],
  ]);

  globalThis.document = {
    activeElement: null,
    body: {},
    addEventListener() {},
    createElement() {
      return node();
    },
    getElementById(id) {
      return nodes.get(id) || null;
    },
  };

  return { fields };
}

test('web/index.html defaults RDP security select to nla', () => {
  const html = fs.readFileSync(path.join(__dirname, '../../web/index.html'), 'utf8');
  const match = html.match(/<select[^>]*id="f-security"[^>]*>([\s\S]*?)<\/select>/);
  assert.ok(match, 'f-security select must exist');
  const options = [...match[1].matchAll(/<option\b([^>]*)>/g)].map(m => m[1]);
  assert.ok(options.length >= 3, 'f-security must list security modes');
  assert.ok(options[0].includes('value="nla"'), 'first option must be nla');
  assert.ok(!options.some(attrs => /\bselected\b/i.test(attrs)), 'no non-nla option should be preselected');
});

test('openEditor defaults unset RDP security mode to nla and preserves explicit values', async () => {
  const { fields } = createEditorDom();
  const { openEditor } = await import(
    pathToFileURL(path.join(__dirname, '../../web/js/views/editor.js')).href
  );

  openEditor(null, 'rdp');
  assert.strictEqual(fields.security.value, 'nla');

  openEditor({ id: '1', name: 'RDP Default', protocol: 'rdp', params: { hostname: 'rdp.example' } });
  assert.strictEqual(fields.security.value, 'nla');

  openEditor({
    id: '2',
    name: 'RDP Any',
    protocol: 'rdp',
    params: { hostname: 'rdp.example', security: 'any' },
  });
  assert.strictEqual(fields.security.value, 'any');

  openEditor({
    id: '3',
    name: 'RDP TLS',
    protocol: 'rdp',
    params: { hostname: 'rdp.example', security: 'tls' },
  });
  assert.strictEqual(fields.security.value, 'tls');
});
