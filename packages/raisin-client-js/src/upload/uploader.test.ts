import { afterEach, describe, expect, it, vi } from 'vitest';
import { Uploader } from './uploader';
import type { AuthManager } from '../auth';
import type { FileSource } from './file-source';

const auth = { getAccessToken: () => 'tok' } as unknown as AuthManager;
const source: FileSource = {
  size: 4,
  name: 'a.heic',
  type: 'image/heic',
  slice: async () => new Uint8Array([1, 2, 3, 4]).buffer,
};
const options = { repository: 'r', workspace: 'assets', path: '/a.heic' };
const json = (body: unknown) => new Response(JSON.stringify(body), { status: 200 });

/** A fetch that plays the server: create session, accept the chunk, complete. */
function server() {
  const calls: { url: string; method?: string }[] = [];
  const fetchImpl = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
    const u = String(url);
    calls.push({ url: u, method: init?.method });
    if (u.endsWith('/api/uploads')) {
      return json({ upload_id: 'u1', upload_url: '/api/uploads/u1', chunk_size: 4, total_chunks: 1, expires_at: '2999-01-01T00:00:00Z' });
    }
    if (u.endsWith('/api/uploads/u1') && init?.method === 'PATCH') return json({ bytes_received: 4 });
    return json({ node: { path: '/a.heic' }, storage_key: 'k' });
  }) as unknown as typeof fetch;
  return { fetchImpl, calls };
}

describe('Uploader chunk transport', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('sends chunks with the caller\'s fetch, even in a browser, and never opens an XHR', async () => {
    const xhr = vi.fn(() => {
      throw new Error('an XHR must not be created when the caller gave a fetch');
    });
    vi.stubGlobal('window', {});
    vi.stubGlobal('XMLHttpRequest', xhr);
    const { fetchImpl, calls } = server();
    const up = new Uploader({ baseUrl: 'http://engine.test', authManager: auth, fetchImpl }, source, options);
    await up.start();
    expect(xhr).not.toHaveBeenCalled();
    expect(calls.map((c) => c.method)).toEqual(['POST', 'PATCH', 'POST']);
  });

  it('still uses XHR in a browser when the caller gave no fetch (live progress)', async () => {
    const opened: string[] = [];
    class FakeXhr {
      upload: { onprogress?: (e: unknown) => void } = {};
      onload?: () => void;
      onerror?: () => void;
      status = 200;
      statusText = 'OK';
      responseText = JSON.stringify({ bytes_received: 4 });
      open(method: string, url: string) {
        opened.push(`${method} ${url}`);
      }
      setRequestHeader() {}
      getAllResponseHeaders() {
        return '';
      }
      send() {
        queueMicrotask(() => this.onload?.());
      }
    }
    vi.stubGlobal('window', {});
    vi.stubGlobal('XMLHttpRequest', FakeXhr);
    const { fetchImpl } = server();
    // The session calls use the global fetch when none is given.
    vi.stubGlobal('fetch', fetchImpl);
    const up = new Uploader({ baseUrl: 'http://engine.test', authManager: auth }, source, options);
    await up.start();
    expect(opened).toEqual(['PATCH http://engine.test/api/uploads/u1']);
  });
});
