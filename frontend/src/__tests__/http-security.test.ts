import { afterEach, describe, expect, it, vi } from 'vitest';
import { createHttpClient, CSRF_HEADER } from '../api/http';
import { safeReviewText } from '../utils/format';

afterEach(() => { sessionStorage.clear(); vi.unstubAllGlobals(); });
describe('web authority', () => {
  it('preserves an origin-scoped tab proof across refresh and removes it on logout', async () => {
    sessionStorage.clear();
    const fetcher = vi.fn().mockResolvedValueOnce(new Response(JSON.stringify({csrf_token: 'tab-proof-fixture'}), {status:200}))
      .mockResolvedValueOnce(new Response(JSON.stringify({session:{csrf_token:'tab-proof-fixture'}}), {status:200}))
      .mockResolvedValueOnce(new Response('{}', {status:200}));
    vi.stubGlobal('fetch', fetcher);
    await createHttpClient().login('one-time-code');
    const refreshed = createHttpClient();
    await refreshed.bootstrap();
    expect(fetcher.mock.calls[1][1].headers[CSRF_HEADER]).toBe('tab-proof-fixture');
    await refreshed.logout();
    expect(sessionStorage.getItem('layeragent:tab-proof:')).toBeNull();
  });
  it('makes bidi and invisible review characters visible', () => {
    const text = safeReviewText('safe\u202Ehidden\u200Btext');
    expect(text).not.toContain('\u202E');
    expect(text).not.toContain('\u200B');
    expect(text).toContain('202e');
    expect(text).toContain('200b');
  });
});
