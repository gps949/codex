const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const vm = require('node:vm');

function createElement(tag, id = '') {
  const listeners = new Map();
  const attrs = new Map();
  let rawValue = '';
  const node = {
    tagName: tag.toUpperCase(),
    id,
    name: '',
    type: '',
    get value() {
      return rawValue;
    },
    set value(next) {
      rawValue = next == null ? '' : String(next);
    },
    checked: false,
    placeholder: '',
    textContent: '',
    className: '',
    hidden: false,
    disabled: false,
    open: false,
    dataset: {},
    children: [],
    parentNode: null,
    isConnected: true,
    classList: { toggle() {}, add() {}, remove() {} },
    setAttribute(key, value) {
      attrs.set(key, String(value));
    },
    getAttribute(key) {
      return attrs.get(key) ?? null;
    },
    append(...items) {
      for (const item of items) {
        if (item && typeof item === 'object') {
          item.parentNode = node;
          node.children.push(item);
        }
      }
    },
    prepend(...items) {
      for (const item of items.reverse()) {
        if (item && typeof item === 'object') {
          item.parentNode = node;
          node.children.unshift(item);
        }
      }
    },
    replaceChildren(...items) {
      node.children = [];
      node.append(...items);
    },
    remove() {
      if (!node.parentNode) return;
      const index = node.parentNode.children.indexOf(node);
      if (index >= 0) node.parentNode.children.splice(index, 1);
      node.parentNode = null;
    },
    addEventListener(type, handler) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(handler);
    },
    async dispatch(type, event = {}) {
      const handlers = listeners.get(type) || [];
      const payload = { preventDefault() {}, ...event };
      for (const handler of handlers) await handler(payload);
    },
    querySelector(selector) {
      return node.querySelectorAll(selector)[0] || null;
    },
    querySelectorAll(selector) {
      const results = [];
      const walk = (current) => {
        for (const child of current.children) {
          if (
            (selector.startsWith('#') && child.id === selector.slice(1)) ||
            (selector === 'button' && child.tagName === 'BUTTON') ||
            (selector === '[data-focus-key]' && child.dataset.focusKey) ||
            (selector === '[data-time-kind]' && child.dataset.timeKind) ||
            (selector === '[data-i18n]' && child.getAttribute('data-i18n')) ||
            (selector === 'dt' && child.tagName === 'DT') ||
            (selector === 'dd' && child.tagName === 'DD')
          )
            results.push(child);
          walk(child);
        }
      };
      walk(node);
      return results;
    },
    focus() {},
    showModal() {
      node.open = true;
    },
    close() {
      node.open = false;
      return node.dispatch('close');
    },
    reportValidity() {
      return true;
    },
  };
  return node;
}

async function runHarness(initialSettings, search = '', inventoryOverrides = {}) {
  const byId = new Map();
  const getById = (id) => {
    if (!byId.has(id)) byId.set(id, createElement('div', id));
    return byId.get(id);
  };
  const root = getById('app');
  getById('account-filter').value = 'all';
  const operations = [];
  let currentSettings = { ...initialSettings };
  const makeInventory = () => ({
    hostNow: 1_700_000_000,
    primaryLogin: null,
    resetJournals: [],
    paused: false,
    manualSelection: false,
    activeProfileId: null,
    accounts: [],
    settings: { ...currentSettings },
    loginJobs: [],
    apiAccounts: [],
    apiSelection: { type: 'subscription' },
    apiFallback: { mode: 'off' },
    ...inventoryOverrides,
  });
  const storage = new Map([['codex.accountManager.sessionToken', 'fixture-session']]);
  const windowObj = {
    addEventListener() {},
    dispatchEvent() {},
    AccountManagerLifecycle: { connect() {}, stop() {} },
    AccountManagerPrimary: { render() {}, updateRuntime() {} },
    AccountManagerWarmup: { render() {} },
    AccountManagerResetJournal: { render() {} },
  };
  const documentObj = {
    documentElement: { lang: 'en' },
    activeElement: null,
    getElementById: getById,
    createElement(tag) {
      return createElement(tag);
    },
    createTextNode(text) {
      return { textContent: String(text) };
    },
    querySelectorAll(selector) {
      return root.querySelectorAll(selector);
    },
    addEventListener() {},
  };
  const context = vm.createContext({
    window: windowObj,
    document: documentObj,
    location: {
      origin: 'http://127.0.0.1:4123',
      href: `http://127.0.0.1:4123/${search}`,
      search,
      hash: '',
      pathname: '/',
    },
    history: { replaceState() {} },
    URL,
    URLSearchParams,
    AbortSignal: { timeout: () => undefined },
    CustomEvent: class CustomEvent {
      constructor(type, init = {}) {
        this.type = type;
        this.detail = init.detail;
      }
    },
    sessionStorage: {
      getItem: (key) => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, String(value)),
      removeItem: (key) => storage.delete(key),
    },
    setTimeout: () => 1,
    clearTimeout() {},
    console,
    fetch: async (path, options = {}) => {
      if (path === '/api/inventory') {
        return { ok: true, status: 200, json: async () => makeInventory() };
      }
      if (path === '/api/preferences') {
        return { ok: true, status: 200, json: async () => ({ language: 'en' }) };
      }
      if (path === '/api/operation') {
        const body = JSON.parse(options.body);
        operations.push(body);
        if (body.type === 'settings') {
          for (const [key, value] of Object.entries(body.values)) {
            if (value === null) currentSettings[key] = null;
            else currentSettings[key] = value;
          }
        }
        return {
          ok: true,
          status: 200,
          json: async () => ({ message: 'Pool settings saved.', data: {} }),
        };
      }
      throw new Error(`Unexpected fetch: ${path}`);
    },
  });
  windowObj.window = windowObj;
  const webui = join(__dirname, 'webui');
  for (const file of ['messages.js', 'guidance.js', 'reset-operations.js', 'app.js']) {
    vm.runInContext(readFileSync(join(webui, file), 'utf8'), context, { filename: file });
  }
  await new Promise((resolve) => setImmediate(resolve));
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(getById('global-error').hidden, true, getById('global-error').textContent);
  return {
    operations,
    getById,
    async openSettings() {
      await getById('edit-settings').dispatch('click');
      const body = getById('dialog-body');
      const preview = body.children[2];
      return {
        field: (name) => body.querySelector(`#field-${name}`),
        previewTexts: () =>
          preview.querySelectorAll('dt').map((dt, index) => [
            dt.textContent,
            preview.querySelectorAll('dd')[index]?.textContent,
          ]),
        previewRaw: () => preview.children[0]?.textContent || '',
        async submit() {
          await getById('action-form').dispatch('submit');
        },
        async close() {
          await getById('action-dialog').close();
        },
      };
    },
  };
}

(async () => {
  // 1. Unset threshold: unrelated changes leave it untouched; explicit 95% is persisted.
  const unset = await runHarness({
    rotation_strategy: 'smart',
    preemptive_switch_percent: null,
    window_warmup: true,
  });
  let dialog = await unset.openSettings();
  const threshold = dialog.field('preemptive_switch_percent');
  assert.equal(threshold.value, '', 'Unset threshold renders blank instead of 95');
  assert.equal(threshold.placeholder, 'Default (95% / 98% mid-turn)');
  assert.equal(threshold.required, undefined);
  assert.equal(dialog.previewRaw(), 'No changes selected.');

  // Toggle an unrelated checkbox; preemptive_switch_percent must stay absent from payload.
  const warmup = dialog.field('window_warmup');
  warmup.checked = false;
  await warmup.dispatch('change');
  assert.deepEqual(dialog.previewTexts(), [['Warm up standby windows', 'Off']]);
  await dialog.submit();
  assert.deepEqual(unset.operations.at(-1), {
    type: 'settings',
    values: { window_warmup: false },
  });
  await dialog.close();

  // Reopen with threshold still unset; entering explicit 95 must be detected and saved.
  dialog = await unset.openSettings();
  const explicit = dialog.field('preemptive_switch_percent');
  assert.equal(explicit.value, '');
  explicit.value = '95';
  await explicit.dispatch('input');
  assert.deepEqual(dialog.previewTexts(), [['Switch before used quota (%)', '95']]);
  await dialog.submit();
  assert.deepEqual(unset.operations.at(-1), {
    type: 'settings',
    values: { preemptive_switch_percent: 95 },
  });
  await dialog.close();

  // Reopen with explicit 95; clearing it restores the default via null.
  dialog = await unset.openSettings();
  const clearing = dialog.field('preemptive_switch_percent');
  assert.equal(clearing.value, '95');
  assert.equal(dialog.previewRaw(), 'No changes selected.');
  clearing.value = '';
  await clearing.dispatch('input');
  assert.deepEqual(dialog.previewTexts(), [
    ['Switch before used quota (%)', 'Default (95% / 98% mid-turn)'],
  ]);
  await dialog.submit();
  assert.deepEqual(unset.operations.at(-1), {
    type: 'settings',
    values: { preemptive_switch_percent: null },
  });
  await dialog.close();

  // Switching presets while threshold is unset keeps it blank rather than writing "null".
  dialog = await unset.openSettings();
  const preset = dialog.field('preset');
  preset.value = 'earlier';
  await preset.dispatch('change');
  assert.equal(dialog.field('preemptive_switch_percent').value, '');
  await dialog.submit();
  assert.deepEqual(unset.operations.at(-1), {
    type: 'settings',
    values: { rotation_strategy: 'earliest_reset', return_to_preferred: false },
  });
  await dialog.close();

  // Chinese locale translates placeholder and clear-to-default preview.
  const zh = await runHarness({ preemptive_switch_percent: 95 }, '?lang=zh-CN');
  const zhDialog = await zh.openSettings();
  const zhField = zhDialog.field('preemptive_switch_percent');
  assert.equal(zhField.placeholder, '默认（95% / 任务中 98%）');
  zhField.value = '';
  await zhField.dispatch('input');
  assert.deepEqual(zhDialog.previewTexts(), [
    ['提前切换的已用额度阈值（%）', '默认（95% / 任务中 98%）'],
  ]);
  await zhDialog.close();

  // Manual subscription selection exposes the resume-automatic button and Chinese refresh icon.
  const manualFixture = {
    manualSelection: true,
    activeProfileId: 'seat-1',
    accounts: [
      {
        profileId: 'seat-1',
        label: 'Work',
        priority: 0,
        disabled: false,
        loginState: 'signedIn',
        availability: 'coolingDown',
        rateLimits: { primary: null, secondary: null },
      },
    ],
  };
  const manualEn = await runHarness({ rotation_strategy: 'smart' }, '', manualFixture);
  assert.equal(manualEn.getById('selection-title').textContent, 'Manual subscription selection');
  assert.equal(manualEn.getById('automatic').hidden, false);
  assert.equal(manualEn.getById('automatic').textContent, 'Resume automatic selection');
  await manualEn.getById('automatic').dispatch('click');
  assert.equal(manualEn.getById('dialog-title').textContent, 'Resume automatic selection');
  await manualEn.getById('action-form').dispatch('submit');
  assert.deepEqual(manualEn.operations.at(-1), { type: 'automatic' });

  const manualZh = await runHarness({ rotation_strategy: 'smart' }, '?lang=zh-CN', manualFixture);
  assert.equal(manualZh.getById('selection-title').textContent, '手动选择的订阅账号');
  assert.equal(manualZh.getById('automatic').hidden, false);
  assert.equal(manualZh.getById('automatic').textContent, '恢复自动调度');
  const zhRowButtons = manualZh.getById('account-rows').querySelectorAll('button');
  const zhRefresh = zhRowButtons.find((btn) => btn.textContent.includes('刷新额度'));
  assert.ok(zhRefresh, 'expected Chinese refresh quota button');
  assert.ok(
    zhRefresh.children.some((child) => child.textContent === '↻'),
    'expected Chinese Refresh quota button to preserve its ↻ icon',
  );

  console.log('WebUI settings dialog harness: unset, explicit 95%, clear to default, presets, and manual selection passed');
})().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
