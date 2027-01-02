"""Run through GROVE_TEST_LOGIN_SCRIPT in the local CLI + controller fixture."""
import json
import os
import subprocess
import sys
from pathlib import Path
from playwright.sync_api import sync_playwright, expect

origin = os.environ['GROVE_PASSKEY_ORIGIN']
assert origin.startswith('https://localhost:') and os.environ['GROVE_GATEWAY'].startswith('127.0.0.1:')
def cli(*args):
    return subprocess.check_output([sys.argv[1], *args], text=True, timeout=10)

secret = json.loads(cli('credentials','add','api'))['secret']
server = subprocess.Popen(['node', Path(__file__).resolve().parents[1] / 'passkey-fixture.js'],
                          stdout=subprocess.PIPE, text=True)
try:
    assert server.stdout.readline().strip() == 'ready'
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        page = browser.new_page(ignore_https_errors=True, viewport={'width':390,'height':844}, has_touch=True)
        page.set_default_timeout(5000)
        page.on('pageerror', lambda e: print(e, file=sys.stderr))
        cdp = page.context.new_cdp_session(page)
        cdp.send('WebAuthn.enable')
        cdp.send('WebAuthn.addVirtualAuthenticator', {'options': {
            'protocol':'ctap2', 'transport':'internal', 'hasResidentKey':True,
            'hasUserVerification':True, 'isUserVerified':True, 'automaticPresenceSimulation':True}})
        page.goto(origin)
        # Playwright clicks auto-scroll even inside an overflow-hidden card.
        # Hit-test before interacting so a clipped form fails the test.
        expect(page.locator('#connection')).to_have_text('Signed out')
        for width, height in [(1366, 768), (844, 390), (320, 520), (390, 844)]:
            page.set_viewport_size({'width': width, 'height': height})
            for selector in ['#passkey', '#login input', '#login button[type=submit]']:
                assert page.locator(selector).evaluate('''e => {
                    const r = e.getBoundingClientRect()
                    return document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === e
                }'''), (width, height, selector)
        page.locator('#login input').fill('invalid-key')
        page.locator('#login button[type=submit]').click()
        expect(page.locator('#login output')).to_contain_text('verify the API key')
        page.locator('#login input').fill('  ' + secret + '  ')
        page.locator('#login button[type=submit]').click()
        # Simulate mobile browsers with WebAuthn but no JSON helpers.
        page.evaluate('''() => {
            delete PublicKeyCredential.parseCreationOptionsFromJSON
            delete PublicKeyCredential.parseRequestOptionsFromJSON
            delete PublicKeyCredential.prototype.toJSON
        }''')
        page.locator('#profile').click()
        with page.expect_response('**/api/passkey-link') as linked:
            page.get_by_text('Register passkey',exact=True).click()
        assert linked.value.ok, linked.value.text()
        key = linked.value.json()['id']
        page.locator('#profile').click()
        page.get_by_role('button', name='Sign out', exact=True).click()
        with page.expect_response('**/api/passkey-login') as login:
            page.locator('#passkey').click()
        assert login.value.ok, login.value.text()
        expect(page.locator('#profile')).to_have_text('human:alice')
        replay = page.evaluate("""async data => (await fetch('/api/passkey-login', {
          method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(data)
        })).status""",login.value.request.post_data_json)
        assert replay == 401
        env = {k:v for k,v in os.environ.items() if k not in ['DISPLAY','WAYLAND_DISPLAY']}
        proc = subprocess.Popen([sys.argv[1],'login','passkey'], env=env, text=True,
                                stdout=subprocess.PIPE,stderr=subprocess.PIPE)
        try:
            assert 'Open this URL' in proc.stderr.readline()
            url = proc.stderr.readline().strip()
            assert url.startswith(origin + '/#cli=')
            page.goto(url)
            page.locator('#passkey').click()
            page.wait_for_url('http://127.0.0.1:*/callback?**')
            assert proc.wait(10) == 0, proc.stderr.read()
            assert 'human:alice' in proc.stdout.read()
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
        assert key in cli('identity','status')
        cli('credentials','revoke',key)
        denied_session = subprocess.run([sys.argv[1], 'identity', 'status'], capture_output=True, timeout=10)
        assert denied_session.returncode != 0
        page.context.clear_cookies()
        page.goto(origin)
        with page.expect_response('**/api/passkey-login') as denied:
            page.locator('#passkey').click()
        assert denied.value.status == 401
        expect(page.locator('#login output')).to_contain_text('verify the passkey')
        browser.close()
finally:
    server.terminate()
    server.wait()
