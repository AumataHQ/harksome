import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const BRAND_DIR = resolve(dirname(fileURLToPath(import.meta.url)), '..', 'web', 'brand');
const CACHE_CONTROL = 'public, max-age=86400';
const ASSET_CSP =
  "default-src 'none'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; sandbox";
const STYLED_SVG_CSP =
  "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; sandbox";

const ROUTE_SPECS = [
  ['/favicon.ico', 'favicon.ico', 'image/x-icon', ASSET_CSP],
  ['/brand/favicon.ico', 'favicon.ico', 'image/x-icon', ASSET_CSP],
  ['/brand/lockup.svg', 'lockup.svg', 'image/svg+xml', ASSET_CSP],
  ['/brand/lockup-dark.svg', 'lockup-dark.svg', 'image/svg+xml', ASSET_CSP],
  ['/brand/mark.svg', 'mark.svg', 'image/svg+xml', ASSET_CSP],
  ['/brand/favicon.svg', 'favicon.svg', 'image/svg+xml', STYLED_SVG_CSP],
  ['/brand/apple-touch-icon.png', 'apple-touch-icon.png', 'image/png', ASSET_CSP],
  ['/brand/icon-192.png', 'icon-192.png', 'image/png', ASSET_CSP],
  ['/brand/icon-512.png', 'icon-512.png', 'image/png', ASSET_CSP],
  ['/brand/maskable-512.png', 'maskable-512.png', 'image/png', ASSET_CSP],
  ['/brand/site.webmanifest', 'site.webmanifest', 'application/manifest+json', ASSET_CSP],
  ['/brand/public-sans.woff2', 'public-sans.woff2', 'font/woff2', ASSET_CSP],
  ['/brand/public-sans-italic.woff2', 'public-sans-italic.woff2', 'font/woff2', ASSET_CSP],
  ['/brand/public-sans-license.txt', 'PUBLIC-SANS-LICENSE.txt', 'text/plain; charset=utf-8', ASSET_CSP],
];

const FILE_CACHE = new Map();
const BRAND_ASSETS = new Map(
  ROUTE_SPECS.map(([route, filename, contentType, csp]) => {
    if (!FILE_CACHE.has(filename)) {
      FILE_CACHE.set(filename, readFileSync(join(BRAND_DIR, filename)));
    }
    return [route, { contentType, csp, body: FILE_CACHE.get(filename) }];
  })
);

export function serveBrandAsset(pathname, res, headers = {}) {
  const asset = typeof pathname === 'string' ? BRAND_ASSETS.get(pathname) : undefined;
  if (!asset) return false;
  res.writeHead(200, {
    ...headers,
    'Content-Type': asset.contentType,
    'Cache-Control': CACHE_CONTROL,
    'X-Content-Type-Options': 'nosniff',
    'Content-Security-Policy': asset.csp,
  });
  res.end(asset.body);
  return true;
}
