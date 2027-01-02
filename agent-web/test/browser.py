"""Local browser smoke tests. Only the in-memory demo is used."""
import os
import socket
import subprocess
from pathlib import Path
from playwright.sync_api import sync_playwright, expect
from navigation import check_navigation
from chat_progress import check_chat_progress

with socket.socket() as probe:
    probe.bind(('127.0.0.1', 0))
    port = probe.getsockname()[1]
origin = f'http://127.0.0.1:{port}'
env = {**os.environ, 'PORT':str(port), 'HOST':'127.0.0.1', 'GROVE_ORIGIN':origin}
process = subprocess.Popen(['node','server.js','--demo'],env=env,stdout=subprocess.PIPE,text=True)
try:
    assert origin in process.stdout.readline()
    with sync_playwright() as p:
        browser = p.chromium.launch()
        for width,height in [(1366,850),(390,844),(320,640)]:
            page = browser.new_page(viewport={'width':width,'height':height},has_touch=width<600)
            errors=[]
            page.on('pageerror',lambda e:errors.append(str(e)))
            page.on('console',lambda msg:print(msg.text) if msg.type=='error' else None)
            page.goto(origin)
            expect(page.locator('#connection')).to_have_text('Demo')
            def check(view):
                assert not errors, errors
                assert page.evaluate('document.documentElement.scrollWidth <= innerWidth')
                if os.getenv('TMPWEB'):
                    page.screenshot(path=Path(os.environ['TMPWEB'])/f'{view}{width}.png')
            check('home')
            page.locator('.choose').first.click()
            check('details')
            resources=page.get_by_role('button', name='Resources', exact=True)
            resources.click()
            cpu=page.get_by_label('agent CPU millicores')
            expect(cpu).to_have_value('2000')
            cpu.fill('350')
            page.locator('.gpu-option').click()
            assert page.locator('#prompt').evaluate('d=>d.scrollWidth <= d.clientWidth')
            check('resources')
            page.locator('.sizing .primary').click()
            resources.click()
            expect(cpu).to_have_value('350')
            expect(page.locator('.gpu-option input')).to_be_checked()
            page.get_by_text('Defaults',exact=True).click()
            expect(cpu).to_have_value('2000')
            page.locator('.sizing .primary').click()
            page.get_by_text('Create subagent',exact=True).first.click()
            check('tower')
            page.locator('#compose textarea').fill('Read the daily notes')
            page.locator('#compose button').click()
            expect(page.locator('#paper input[name=name]')).to_have_value('scout')
            page.locator('#paper button').click()
            page.get_by_text('File application',exact=True).click()
            expect(page.locator('#note')).to_contain_text('Created')
            page.locator('#leave').click()
            if width<740:page.locator('#back').click()
            page.get_by_text('scout',exact=True).click()
            page.locator('.actions .primary').first.click()
            page.locator('#compose textarea').fill('Hello')
            page.locator('#compose button').click()
            expect(page.locator('#messages')).to_contain_text('Demo reply')
            page.locator('#leave').click()
            page.locator('[data-view=runs]').click()
            expect(page.locator('#rows .row')).to_have_count(6)
            page.locator('[data-view=field]').click()
            check('field')
            page.locator('#cave').click()
            expect(page.locator('.meadow')).to_contain_text('lumen')
            check('cave')
            wall = page.locator('.wall')
            expect(wall.locator('canvas')).to_have_count(8)
            assert wall.evaluate('''wall => {
                const frames = [...wall.querySelectorAll('canvas')].map(c => c.getBoundingClientRect())
                const bounds = wall.getBoundingClientRect()
                return frames.every((r, i) => r.width >= 96 &&
                    (!i || r.left > frames[i-1].right) &&
                    (r.left >= bounds.right || (r.left >= bounds.left && r.right <= bounds.right)))
            }''')
            next_page = page.get_by_role('button', name='Next drawings')
            expect(next_page).to_be_visible()
            for _ in range(4):
                x, end = wall.evaluate('w => [w.scrollLeft, w.scrollWidth - w.clientWidth]')
                if end - x < 1:
                    break
                next_page.click()
                page.wait_for_function("x => document.querySelector('.wall').scrollLeft > x", arg=x)
            expect(next_page).to_be_hidden()
            last = wall.get_by_role('button', name='cat by miso')
            expect(last).to_be_in_viewport(ratio=0.99)
            last.click()
            expect(page.locator('#detail')).to_contain_text('miso')
            if width < 740:
                page.locator('#back').click()
            page.locator('[data-view=tree]').click()
            page.locator('#filter').click()
            page.get_by_text('orbit',exact=True).click()
            page.get_by_text('Resume',exact=True).click()
            page.locator('#prompt button').last.click()
            expect(page.locator('#detail')).to_contain_text('Enabled')
            assert not errors, errors
            print(width, 'passed')
            page.close()
        check_navigation(browser, origin)
        check_chat_progress(browser, origin)
        browser.close()
finally:
    process.terminate()
    process.wait(timeout=5)
