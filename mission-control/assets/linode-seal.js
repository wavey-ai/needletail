// Browser-side ECIES sealer for customer Linode Personal Access Tokens.
// Mirrors @wavey/protocol `sealLinodeToken` (`wls1.<kid>.<epk>.<nonce>.<iv>.<ct>`):
// the plaintext token never leaves the browser.
(function () {
  const PREFIX = 'wls1';
  const LABEL = 'wavey/linode-token/v1';

  function b64uEncode(bytes) {
    let bin = '';
    for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  }

  function b64uDecode(str) {
    const pad = str.length % 4 === 0 ? '' : '='.repeat(4 - (str.length % 4));
    const bin = atob(str.replace(/-/g, '+').replace(/_/g, '/') + pad);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  async function sealLinodeToken(publicKey, orgId, rawToken) {
    const token = String(rawToken || '').trim();
    if (!token || token.length < 20 || token.length > 512 || /\s/.test(token)) {
      throw new Error('Paste a valid Linode Personal Access Token (64 characters, no spaces).');
    }
    if (!orgId) throw new Error('An organisation id is required.');
    const subtle = globalThis.crypto && globalThis.crypto.subtle;
    if (!subtle) throw new Error('WebCrypto is not available in this browser.');

    const enc = new TextEncoder();
    const rpk = b64uDecode(publicKey);
    if (rpk.length !== 32) throw new Error('Managed agent public key must be 32 bytes.');

    const kidBytes = new Uint8Array(await subtle.digest('SHA-256', rpk)).slice(0, 16);
    const kid = b64uEncode(kidBytes);

    let recipient;
    let eph;
    try {
      recipient = await subtle.importKey('raw', rpk, { name: 'X25519' }, false, []);
      eph = await subtle.generateKey({ name: 'X25519' }, true, ['deriveBits']);
    } catch (e) {
      throw new Error('This browser does not support WebCrypto X25519 key sealing.');
    }

    const epk = new Uint8Array(await subtle.exportKey('raw', eph.publicKey));
    const shared = await subtle.deriveBits({ name: 'X25519', public: recipient }, eph.privateKey, 256);
    const ikm = new Uint8Array(shared);
    if (ikm.every((b) => b === 0)) {
      throw new Error('X25519 produced an all-zero shared secret; refused.');
    }

    const salt = new Uint8Array(epk.length + rpk.length);
    salt.set(epk, 0);
    salt.set(rpk, epk.length);

    const baseKey = await subtle.importKey('raw', ikm, 'HKDF', false, ['deriveKey']);
    const aesKey = await subtle.deriveKey(
      { name: 'HKDF', hash: 'SHA-256', salt, info: enc.encode(LABEL) },
      baseKey,
      { name: 'AES-GCM', length: 256 },
      false,
      ['encrypt'],
    );

    const nonceBytes = new Uint8Array(16);
    globalThis.crypto.getRandomValues(nonceBytes);
    const nonce = b64uEncode(nonceBytes);

    const iv = new Uint8Array(12);
    globalThis.crypto.getRandomValues(iv);

    const aad = enc.encode(`${LABEL}\norg=${orgId}\nnonce=${nonce}\nkid=${kid}`);
    const ct = new Uint8Array(
      await subtle.encrypt({ name: 'AES-GCM', iv, additionalData: aad }, aesKey, enc.encode(token)),
    );

    return [PREFIX, kid, b64uEncode(epk), nonce, b64uEncode(iv), b64uEncode(ct)].join('.');
  }

  globalThis.needletailSealLinodeToken = sealLinodeToken;
})();
