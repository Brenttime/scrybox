// Test support: lets `node --test` load modules written for Vite. Vite resolves
// extensionless relative imports and plain JSON imports; Node needs `.js` and an
// explicit `with { type: 'json' }`. Import this first, then `await import()` the
// module under test (static imports are linked before this hook registers).
import { register } from 'node:module';

register('data:text/javascript,' + encodeURIComponent(`
export async function resolve(spec, ctx, next) {
  let r;
  try { r = await next(spec, ctx); } catch (e) {
    if (/^\\.\\.?\\//.test(spec) && !/\\.[a-z]+$/i.test(spec)) r = await next(spec + '.js', ctx);
    else throw e;
  }
  return r.url.endsWith('.json') ? { ...r, importAttributes: { type: 'json' } } : r;
}`));
