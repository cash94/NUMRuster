// Run the embedded UI with jsdom. No network access or external JS is required.
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const { test } = require('node:test')
const { JSDOM } = require('jsdom')

const web = path.resolve(__dirname, '../web/public')
const read = name => fs.readFileSync(path.join(web, name), 'utf8')
const fixture = () => JSON.parse(fs.readFileSync(path.join(__dirname, 'fixtures/list.go.json'), 'utf8'))
const tick = () => new Promise(resolve => setImmediate(resolve))

function launch(name, prepare) {
    const { window } = new JSDOM(read(name + '.html'), {
        runScripts: 'outside-only', url: 'http://127.0.0.1:38888/' + name
    })
    for (const script of window.document.scripts) {
        if (script.src) {
            const src = new URL(script.src)
            assert.equal(src.origin, window.location.origin)
            window.eval(read(src.pathname))
        } else {
            prepare(window)
            window.eval(script.textContent)
        }
    }
    return window
}

test('search encodes input, sorts and filters the original Go fields', t => {
    const requests = []
    const window = launch('index', w => {
        w.localStorage.setItem('api_key', 'local-only')
        w.$.ajax = options => {
            requests.push(new URL(options.url, w.location.origin))
            options.success(fixture())
        }
    })
    t.after(() => window.close())
    const $ = window.$
    $('#s').val('Снег & лёд')
    $('#search').trigger('submit')
    assert.equal(requests[0].searchParams.get('query'), 'Снег & лёд')
    assert.equal(requests[0].searchParams.has('apikey'), false)
    assert.equal(window.localStorage.getItem('search'), 'Снег & лёд')
    const titles = () => $('#resultsDiv .webResult p').text()
    assert.equal($('#resultsDiv .webResult').length, 2)
    assert.ok(titles().startsWith('Ёлки'))
    assert.equal($('.webResult .date').first().text().trim(), '2026-01-02')
    assert.equal($('.magneto').first().attr('href'), fixture()[0].Magnet)
    $('[name=type]').val('hdr').trigger('change')
    assert.equal(titles(), fixture()[0].Title)
    $('[name=type]').val('sdr').trigger('change')
    assert.equal(titles(), fixture()[1].Title)
    $('[name=type]').val('').trigger('change')
    $('[name=voice]').val('203').trigger('change')
    assert.equal(titles(), fixture()[1].Title)
    $('[name=voice]').val('Любая').trigger('change')
    $('[name=quality]').val('301').trigger('change')
    assert.equal(titles(), fixture()[0].Title)
    $('[name=quality]').val('Любое').trigger('change')
    $('[name=exclude]').val('Pines').trigger('change')
    assert.equal(titles(), fixture()[1].Title)
    $('.filter-button').trigger('click')
    $('#sortSize').prop('checked', true).trigger('change')
    assert.equal($('#resultsDiv .webResult').length, 2)
    assert.ok(titles().startsWith('Ёлки'))
    assert.equal(window.localStorage.getItem('sort'), 'size')
})

test('overlapping searches discard stale responses and stop rendering old batches', t => {
    const pending = []
    const frames = []
    const window = launch('index', w => {
        w.requestAnimationFrame = fn => frames.push(fn)
        w.$.ajax = options => {
            pending.push(options)
            return { abort: () => { options.aborted = true; options.error() } }
        }
    })
    t.after(() => window.close())
    const $ = window.$
    const search = text => { $('#s').val(text); $('#search').trigger('submit') }
    const results = () => $('#resultsDiv .webResult')
    search('old')
    search('new')
    assert.equal(pending[0].aborted, true)
    const row = fixture()[1]
    const items = Array.from({length: 151}, (_, i) => ({
        ...row, Title: 'Фильм ' + i, AudioQuality: 0, VideoQuality: i === 0 ? 0 : 100
    }))
    pending[1].success(items)
    pending[0].success(fixture())
    assert.ok(results().length > 0 && results().length < items.length)
    assert.equal(frames.length, 1)
    $('[name=quality]').val('0').trigger('change')
    frames.shift()()
    assert.equal(results().length, 1)
    assert.equal(results().find('p').text(), 'Фильм 0')
    $('[name=quality]').val('Любое').trigger('change')
    while (frames.length) frames.shift()()
    assert.equal(results().length, 151)
    search('pending')
    search('')
    assert.equal(pending[2].aborted, true)
    assert.equal(results().length, 0)
    assert.equal($('#loading').css('display'), 'none')
})

test('text fields remain text and unsafe link schemes are dropped', t => {
    const window = launch('index', w => {
        w.localStorage.setItem('search', 'example')
        w.$.ajax = options => options.success([{
            ...fixture()[0], Title: '<b>Example</b>', Link: 'javascript:void(0)', Magnet: 'file:///example'
        }])
    })
    t.after(() => window.close())
    const $ = window.$
    assert.equal($('#resultsDiv p a').text(), '<b>Example</b>')
    assert.equal($('#resultsDiv p b').length, 0)
    assert.equal($('#resultsDiv p a').attr('href'), '#')
    assert.equal($('.magneto').attr('href'), '#')
})

test('loads and saves a full settings payload and displays restart and error states', async t => {
    const initial = { host: 'http://fixture.test', port: '38888', httpsport: '8443', domain: 'media.example.com', useproxy: false,
        proxy: '', tmdbtoken: 'Bearer test', aigkey: 'test', kptoken: 'kp', collections: false }
    const posts = []
    const window = launch('settings', w => {
        w.fetch = async (url, options) => {
            assert.equal(url, '/api/settings')
            if (!options) return {ok: true, json: async () => ({settings:initial})}
            assert.equal(options.method, 'POST')
            assert.equal(options.headers['Content-Type'], 'application/json')
            const body = JSON.parse(options.body)
            posts.push(body)
            if (posts.length === 2) return {ok: false, json: async () => ({error:'Ошибка проверки'})}
            return {ok: true, json: async () => ({settings:body, restart_required:true})}
        }
    })
    t.after(() => window.close())
    await tick()
    const form = window.document.getElementById('settingsForm')
    const message = window.document.getElementById('settingsMessage')
    assert.equal(form.elements.port.value, '38888')
    assert.equal(form.elements.httpsport.value, '8443')
    form.elements.httpsport.value = '9443'
    form.elements.port.value = '30000'
    form.elements.useproxy.checked = true
    const submit = () => form.dispatchEvent(new window.Event('submit', {cancelable:true}))
    submit()
    await tick()
    assert.deepEqual(posts[0], {...initial, port:'30000', httpsport:'9443', useproxy:true})
    assert.ok(message.classList.contains('warning'))
    submit()
    await tick()
    assert.equal(message.textContent, 'Ошибка проверки')
    assert.ok(message.classList.contains('error'))
    assert.equal(form.elements.port.disabled, false)
    window.document.getElementById('reloadSettings').click()
    await tick()
    assert.equal(form.elements.port.value, '38888')
})
