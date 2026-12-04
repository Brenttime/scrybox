import test from 'node:test';
import assert from 'node:assert/strict';
import { tcgplayerUrl, cardmarketUrl, searchUrl, priceSource, noLinkReason } from './marketplaceLinks.js';

const PRODUCT = 'https://partner.tcgplayer.com/c/1/2/3?u=https%3A%2F%2Fwww.tcgplayer.com%2Fproduct%2F123';
const SEARCH = 'https://partner.tcgplayer.com/c/1/2/3?u=https%3A%2F%2Fwww.tcgplayer.com%2Fsearch%2Fmagic%2Fproduct%3Fq%3Dx';

test('tcgplayerUrl: product id first, else only a stored product URL, never a search', () => {
  assert.equal(tcgplayerUrl({ tcgplayer_product_id: 42, tcgplayer_url: SEARCH }), 'https://www.tcgplayer.com/product/42');
  assert.equal(tcgplayerUrl({ tcgplayer_url: PRODUCT }), PRODUCT);
  assert.equal(tcgplayerUrl({ tcgplayer_url: 'https://www.tcgplayer.com/product/9/x' }), 'https://www.tcgplayer.com/product/9/x');
  assert.equal(tcgplayerUrl({ tcgplayer_url: SEARCH }), null);
  assert.equal(tcgplayerUrl(null), null);
});

test('cardmarketUrl: only product URLs (idProduct=)', () => {
  const url = 'https://www.cardmarket.com/en/Magic/Products/Search?idProduct=5';
  assert.equal(cardmarketUrl({ cardmarket_url: url }), url);
  assert.equal(cardmarketUrl({ cardmarket_url: 'https://www.cardmarket.com/en/Magic/Products/Search?searchString=x' }), null);
  assert.equal(cardmarketUrl({}), null);
});

test('searchUrl: encoded name search, none for names without Latin letters', () => {
  const u = new URL(searchUrl({ name: 'Fire // Ice' }));
  assert.equal(u.origin + u.pathname, 'https://www.tcgplayer.com/search/magic/product');
  assert.equal(u.searchParams.get('q'), 'Fire // Ice');
  assert.equal(searchUrl({ name: '稲妻' }), null);
  assert.equal(searchUrl(undefined), null);
});

test('priceSource names Cardmarket only for a real EUR price', () => {
  assert.deepEqual(priceSource({ price_trend: 1.5, price_currency: 'EUR' }), { name: 'Cardmarket', currency: 'EUR' });
  assert.equal(priceSource({ price_trend: 1.5, price_currency: 'USD' }), null);
  assert.equal(priceSource({ price_trend: 1.5 }), null, 'USD is the default');
  assert.equal(priceSource({ price_trend: 0, price_currency: 'EUR' }), null, 'no price, no source');
  assert.equal(priceSource({ price_trend: 2, price_currency: 'JPY' }), null);
});

test('noLinkReason only when neither marketplace link exists', () => {
  assert.equal(noLinkReason({ tcgplayer_product_id: 1 }), null);
  assert.equal(noLinkReason({ cardmarket_url: 'https://www.cardmarket.com/en/Magic/Products/Search?idProduct=5' }), null);
  assert.match(noLinkReason({ name: 'x' }), /No marketplace product/);
});
