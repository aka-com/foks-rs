import assert from 'node:assert/strict';
import test from 'node:test';
import { createElement } from 'react';
import { createServer, type ViteDevServer } from 'vite';

import type { Bridge } from '../src/bridge';
import type { AgentSnapshot } from '../src/model/types';
import { installDom } from './lib/dom-harness';

const dom = installDom({
  url: 'http://localhost/',
  body: '<div id="root"></div><div id="overlays"></div>',
  timers: true,
});

let vite: ViteDevServer;
let ui: typeof import('@testing-library/react');

test.before(async () => {
  ui = await import('@testing-library/react');
  vite = await createServer({
    configFile: new URL('../vite.config.ts', import.meta.url).pathname,
    appType: 'custom',
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
  });
});

test.after(async () => {
  await vite.close();
  dom.window.close();
});

test('lock and unlock do not reopen first run once an account exists', async () => {
  const { App } = (await vite.ssrLoadModule(
    '/src/app-root.tsx',
  )) as typeof import('../src/app-root');
  const { mockBridge } = (await vite.ssrLoadModule(
    '/src/mock-bridge.ts',
  )) as typeof import('../src/mock-bridge');
  const { FIXTURE } = (await vite.ssrLoadModule(
    '/src/fixture.ts',
  )) as typeof import('../src/fixture');
  const { FIRST_RUN_CHECKPOINT_KEY } = (await vite.ssrLoadModule(
    '/src/first-run-state.ts',
  )) as typeof import('../src/first-run-state');

  const unclaimed: AgentSnapshot = {
    ...FIXTURE,
    servers: FIXTURE.servers.map((server) =>
      server.profileName === 'personal'
        ? { ...server, trust: { status: 'unprobed' as const } }
        : server,
    ),
    stores: [],
    accounts: [],
    items: [],
    parties: [],
  };
  // The first boot sees no account and opens first run automatically. The
  // account then exists for every later read, as if first run had added it.
  let current: Bridge = mockBridge(unclaimed);
  const claimed = mockBridge(FIXTURE);
  const bridge = new Proxy({} as Bridge, {
    get: (_target, key) => Reflect.get(current, key) as unknown,
    has: (_target, key) => key in current,
  });

  window.localStorage.removeItem(FIRST_RUN_CHECKPOINT_KEY);
  window.history.replaceState(null, '', '/');
  const rendered = ui.render(createElement(App, { bridge }));
  await rendered.findByRole('heading', { name: 'How are you joining?' });
  current = claimed;
  ui.fireEvent.click(rendered.getByRole('button', { name: 'Leave setup' }));
  await ui.waitFor(() =>
    assert.equal(Boolean(document.querySelector('.first-run-main')), false),
  );

  const header = await ui.waitFor(() => {
    const node = document.querySelector<HTMLButtonElement>('.side .who');
    assert.ok(node);
    return node;
  });
  ui.fireEvent.click(header);
  const lock = await ui.waitFor(() => {
    const button = [
      ...document.querySelectorAll<HTMLButtonElement>('[role="menu"] button'),
    ].find((candidate) => candidate.textContent === 'Lock');
    assert.ok(button);
    return button;
  });
  ui.fireEvent.click(lock);
  await rendered.findByRole('dialog', { name: 'FOKS is locked' });
  ui.fireEvent.click(rendered.getByRole('button', { name: 'Unlock' }));

  // Wait for either outcome so a regression fails on the assertion below.
  await ui.waitFor(
    () =>
      assert.ok(
        document.querySelector('.side .who') ??
          document.querySelector('.first-run-main'),
      ),
    { timeout: 5000 },
  );
  await new Promise((resolve) => setTimeout(resolve, 300));
  // Compare booleans: a failing comparison would otherwise print a jsdom node.
  assert.equal(Boolean(document.querySelector('.first-run-main')), false);
  assert.doesNotMatch(window.location.href, /first-run/);
  rendered.unmount();
  window.localStorage.removeItem(FIRST_RUN_CHECKPOINT_KEY);
});
