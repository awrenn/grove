// The CLI provides public challenge bytes only. Always return the signed
// assertion to a literal loopback address, never a caller-provided host.
export function cliRequest() {
  if (!location.hash.startsWith('#cli=')) return
  const params = new URLSearchParams(location.hash.slice(1))
  history.replaceState(null, '', '/')
  const port = Number(params.get('cli'))
  const state = params.get('state')
  const nonce = params.get('nonce')
  const valid = (s) => typeof s === 'string' && /^[\w-]{43}$/.test(s)
  if (!Number.isInteger(port) || port < 1024 || port > 65535 || !valid(state) || !valid(nonce))
    throw Error('Invalid CLI request')
  return { port, state, nonce }
}

// Older mobile browsers have WebAuthn but lack the JSON conversion helpers.
function decode(text) {
  return Uint8Array.from(atob(text.replaceAll('-', '+').replaceAll('_', '/')), (c) =>
    c.charCodeAt(0)
  )
}

function optionsFromJSON(key, register) {
  const parse = register
    ? PublicKeyCredential.parseCreationOptionsFromJSON
    : PublicKeyCredential.parseRequestOptionsFromJSON
  if (parse) return parse.call(PublicKeyCredential, key)
  const options = { ...key, challenge: decode(key.challenge) }
  if (register) options.user = { ...key.user, id: decode(key.user.id) }
  for (const field of ['excludeCredentials', 'allowCredentials']) {
    if (key[field]) options[field] = key[field].map((item) => ({ ...item, id: decode(item.id) }))
  }
  return options
}

function credentialJSON(key) {
  if (key.toJSON) return key.toJSON()
  const response = {}
  for (const field of [
    'clientDataJSON',
    'attestationObject',
    'authenticatorData',
    'signature',
    'userHandle',
  ]) {
    const data = key.response[field]
    if (!data) continue
    let binary = ''
    for (const byte of new Uint8Array(data)) binary += String.fromCharCode(byte)
    response[field] = btoa(binary).replaceAll('+', '-').replaceAll('/', '_').replace(/=+$/, '')
  }
  return {
    id: key.id,
    rawId: key.id,
    type: key.type,
    response,
    clientExtensionResults: key.getClientExtensionResults(),
  }
}

export async function usePasskey(api, register, cli) {
  const { challenge, publicKey } = cli
    ? { publicKey: { rpId: location.hostname, challenge: cli.nonce, userVerification: 'required' } }
    : await api(register ? 'passkey-register' : 'passkey-challenge')
  const options = optionsFromJSON(publicKey, register)
  let credential
  try {
    credential = register
      ? await navigator.credentials.create({ publicKey: options })
      : await navigator.credentials.get({ publicKey: options })
  } catch (e) {
    if (e.name === 'InvalidStateError') throw Error('Passkey already registered.')
    if (e.name === 'NotAllowedError') throw Error('Passkey cancelled or unavailable.')
    throw e
  }
  credential = credentialJSON(credential)
  if (cli) {
    const query = new URLSearchParams({ state: cli.state, code: JSON.stringify(credential) })
    location.replace('http://127.0.0.1:' + cli.port + '/callback?' + query)
    return
  }
  return api(register ? 'passkey-link' : 'passkey-login', { challenge, credential })
}
