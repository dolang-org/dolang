import { defineConfig } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  // Each test loads its own page in a fresh context, so they spread across
  // workers rather than running a file at a time.
  fullyParallel: true,
  timeout: 30_000,
  use: { baseURL: 'http://127.0.0.1:4173', browserName: 'chromium' },
  webServer: { command: 'node tests/server.mjs', url: 'http://127.0.0.1:4173', reuseExistingServer: !process.env.CI },
});
