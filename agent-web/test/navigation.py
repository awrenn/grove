"""Exercise real browser storage with stable synthetic identities across loads."""
from playwright.sync_api import expect


def check_navigation(browser, origin):
    page = browser.new_page(viewport={'width': 390, 'height': 640}, has_touch=True)
    page.set_default_timeout(5000)
    # Control the feed independently of page lifetime and network timing.
    page.add_init_script("""
      window.EventSource = class extends EventTarget {
        constructor() { super(); window.source = this }
        close() {}
      }
    """)
    session = {'user': 'alice', 'view': 'session-a'}
    agents = [dict(kind='agent', uid=str(i), name=f'agent-{i:02}', state='Enabled',
                   created=1, doodles={'sun': 'yy/yy'}) for i in range(25)]
    agents[1]['owner'] = '0'
    agents[-1]['state'] = 'Suspended'
    archive = [dict(kind='run', uid='run-'+str(i), agent=str(i), phase='Succeeded',
                    name=f'job-{i}', started=f'2026-02-0{i}T00:00:00Z') for i in (1,2)]
    reads = []
    def read(route):
        data = route.request.post_data_json
        reads.append(data)
        route.fulfill(json={'messages': [], 'enabled': True})
    page.route('**/api/session', lambda r: r.fulfill(json=session))
    page.route('**/api/history', lambda r: r.fulfill(json={'runs': archive}))
    page.route('**/api/mail', read)
    errors = []
    page.on('pageerror',lambda e: errors.append(str(e)))

    def load(reconnect=False):
        if reconnect:
            page.evaluate('window.previous = source; source.onerror();')
            expect(page.locator('#connection')).to_have_text('Reconnecting')
            page.locator('#refresh').click()
            page.wait_for_function('source !== previous')
        elif page.url == 'about:blank':
            page.goto(origin)
        else:
            page.reload()
        page.wait_for_function('!!window.source')
        page.evaluate("""updated => source.dispatchEvent(new MessageEvent('fleet.snapshot',
          {data: JSON.stringify({updated})}))""", agents)
        expect(page.locator('#connection')).to_have_text('Live')

    load()
    page.locator('#filter').click()
    page.get_by_role('button', name='Toggle agent-00').click()
    page.locator('#rows').get_by_text('agent-22',exact=True).click()
    page.get_by_role('button',name='Chat',exact=True).click()
    page.locator('#compose textarea').fill('private draft')
    session['view'] = 'session-b'
    load()
    expect(page.locator('.chatHead h2')).to_contain_text('agent-22')
    expect(page.locator('#compose textarea')).to_have_value('')
    expect(page.locator('#note')).to_contain_text('Send a message')
    assert len(reads) == 2 and all(r['uid']=='22' and 'body' not in r for r in reads)
    page.locator('#leave').click()
    expect(page.locator('#detail h2')).to_have_text('agent-22')
    page.locator('#back').click()
    assert page.locator('#rows').evaluate('e=>e.scrollTop') > 0
    expect(page.locator('#filter')).to_have_attribute('aria-pressed','true')
    expect(page.locator('#rows')).not_to_contain_text('agent-01')
    page.locator('[data-view=field]').click()
    page.locator('#cave').click()
    page.get_by_role('button',name='Next drawings').click()
    page.wait_for_function("document.querySelector('.wall').scrollLeft > 0")
    load()
    expect(page.locator('#title')).to_have_text('Sleeping cave')
    assert page.locator('.wall').evaluate('e=>e.scrollLeft') > 0
    load(reconnect=True)
    expect(page.locator('#title')).to_have_text('Sleeping cave')
    assert page.locator('.wall').evaluate('e=>e.scrollLeft') > 0
    page.locator('.meadow').get_by_text('agent-03', exact=True).click()
    agents[3]['created'] = 4102444800  # awake
    load()
    expect(page.locator('#detail h2')).to_have_text('agent-03')
    page.locator('#back').click()
    expect(page.locator('#cave')).to_have_text('Cave')
    page.locator('[data-view=runs]').click()
    page.locator('#rows').get_by_text('agent-01',exact=True).click()
    load()
    expect(page.locator('#detail')).to_contain_text('run-1')
    archive[0]['uid'] = 'replacement'
    load()
    expect(page.locator('#detail')).to_contain_text('replacement')
    page.get_by_text('Create subagent',exact=True).click()
    page.locator('#paper input[name=name]').fill('unsaved')
    load()
    expect(page.locator('#detail')).to_contain_text('replacement')
    expect(page.locator('#conversation')).not_to_be_visible()
    stored = page.evaluate('JSON.stringify(localStorage)')
    for secret in ('private draft','unsaved','session-b'):
        assert secret not in stored
    session.update(user='bob',view='session-c')
    load()
    expect(page.locator('#title')).to_have_text('Agent tree')
    expect(page.locator('#filter')).to_have_attribute('aria-pressed','false')
    expect(page.locator('#rows')).to_contain_text('agent-01')
    # Restrictive browsers can still sign in and select rows.
    page.route('**/navigation.wasm', lambda r: r.abort())
    load()
    page.locator('#rows').get_by_text('agent-06', exact=True).click()
    load()
    expect(page.locator('#detail h2')).to_have_text('agent-06')
    assert not errors, errors
    page.close()
    print('Navigation restore passed')
