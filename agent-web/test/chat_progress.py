"""Exercise the browser mailbox with a transient read failure and a failed turn."""
from playwright.sync_api import expect


def check_chat_progress(browser, origin):
    page = browser.new_page(viewport={"width": 390, "height": 700})
    page.add_init_script("window.EventSource = class extends EventTarget { constructor(){super();window.feed=this} close(){} }")
    page.route("**/api/session", lambda r: r.fulfill(json={"user":"alice","view":"chat"}))
    posts = []
    reads = []
    def mail(route):
        data = route.request.post_data_json
        assert data["uid"] == "target"
        if "body" in data:
            posts.append(data["body"])
            return route.fulfill(json={"sent":len(posts)})
        rows = []
        result = dict(human="alice", enabled=True, messages=rows, cutoff=0)
        if posts:
            if not data["after"]:
                rows.append([dict(id=1, source="alice"), posts[0]])
            if len(posts) == 1:
                reads.append(data.get("track"))
                if len(reads) == 2:
                    return route.fulfill(status=502, json={"error":"transient"})
                phase = {1:"starting", 3:"working"}.get(len(reads), "failed")
                result["progress"] = dict(id=1, state=phase, run="abcdef012345", reason="connection")
            elif data["after"] == 1:
                rows.extend([[dict(id=2,source="alice"),posts[1]],
                             [dict(id=3,source="target",in_reply_to=2),"Recovered"]])
                result["progress"] = dict(id=2,state="finished")
        route.fulfill(json=result)
    page.route("**/api/mail", mail)
    page.goto(origin)
    page.wait_for_function("!!window.feed")
    agent = dict(kind="agent", uid="target", name="optimizer", state="Enabled", created=1)
    page.evaluate("""agent => feed.dispatchEvent(new MessageEvent('fleet.snapshot',
        {data: JSON.stringify({updated:[agent]})}))""", agent)
    page.locator(".choose").first.click()
    page.get_by_role("button", name="Chat", exact=True).click()
    note = page.locator("#note")
    expect(note).to_contain_text("Send a message")
    field = page.locator("#compose textarea")
    field.fill("check status")
    field.press("Enter")
    expect(note).to_contain_text("Starting optimizer")
    expect(note).to_contain_text("Checking again")
    expect(note).to_contain_text("optimizer is working")
    expect(note).to_contain_text("Run abcdef01")
    expect(note).to_contain_text("model connection failed")
    assert reads == [1]*4
    page.locator("#leave").click()
    page.get_by_role("button", name="Chat", exact=True).click()
    page.get_by_text("Review & retry", exact=True).click()
    expect(field).to_have_value("check status")
    assert posts == ["check status"]
    field.press("Enter")
    expect(page.locator("#messages")).to_contain_text("Recovered")
    expect(note).to_be_empty()
    assert posts == ["check status"]*2
    page.close()
