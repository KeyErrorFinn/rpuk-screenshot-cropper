import { readFile } from 'node:fs/promises'
import { beforeAll, beforeEach, expect, test, vi } from 'vitest'

const { invoke, handlers } = vi.hoisted(() => ({ invoke: vi.fn(), handlers: new Map() }))
vi.mock('@tauri-apps/api/core', () => ({ invoke }))
vi.mock('@tauri-apps/api/event', () => ({
    listen: async (event, handler) => {
        if (!handlers.has(event)) handlers.set(event, new Set())
        handlers.get(event).add(handler)
        return () => handlers.get(event).delete(handler)
    }
}))
const emit = (event, payload) => handlers.get(event)?.forEach((handler) => handler({ payload }))

beforeAll(async () => {
    await import('@renderer/bridge')
})
beforeEach(() => {
    invoke.mockReset().mockResolvedValue(null)
    document.body.innerHTML = ''
})

test('offers exactly the functions the Electron version had', async () => {
    const contract = await readFile('src/shared/rendererApi.d.ts', 'utf8')
    const functions = [
        ...contract
            .slice(contract.indexOf('interface RendererApi'))
            .matchAll(/(?:^ {4}|; )(\w+)\(/gm)
    ].map((match) => match[1])
    expect(functions).toHaveLength(42)
    expect(Object.keys(window.api).sort()).toEqual(functions.sort())
})

test('every command exists in Rust', async () => {
    const source = await readFile('src/renderer/src/bridge.js', 'utf8')
    const rust = await readFile('src-tauri/src/lib.rs', 'utf8')
    const shortcuts = await readFile('src/renderer/src/lib/keyboardShortcuts.js', 'utf8')
    const used = new Set(
        [
            ...source.matchAll(/(?:call|send|bytes)\(\s*'(\w+)'/g),
            ...shortcuts.matchAll(/'(window_\w+)'/g)
        ].map((match) => match[1])
    )
    const registered = new Set([...rust.matchAll(/commands::(\w+)/g)].map((match) => match[1]))
    expect([...used].sort()).toEqual([...registered].sort())
})

test('turns times into dates and files into byte arrays', async () => {
    invoke.mockResolvedValueOnce([{ name: 'a.png', modified: 1000 }])
    expect(await window.api.getScreenshots('C:/in')).toEqual([
        { name: 'a.png', modified: new Date(1000) }
    ])
    invoke.mockResolvedValueOnce(new Uint8Array([1, 2]).buffer)
    expect(await window.api.getSourceImage('C:/in', 'a.png')).toEqual(new Uint8Array([1, 2]))
})

test('tells missing values apart from empty ones', async () => {
    invoke.mockResolvedValueOnce([])
    expect(await window.api.getSettings()).toBeUndefined()
    invoke.mockResolvedValueOnce([null])
    expect(await window.api.getPreference('cropRecoveryNotice')).toBeNull()
    invoke.mockResolvedValueOnce([])
    expect(await window.api.selectFolder()).toBeUndefined()
})

test('failures are real errors, except for one-way actions', async () => {
    invoke.mockRejectedValue('Folder is gone')
    await expect(window.api.getFolderHealth()).rejects.toThrow(new Error('Folder is gone'))
    const log = vi.spyOn(console, 'error').mockImplementation(() => {})
    expect(window.api.copyText('x')).toBeUndefined()
    await vi.waitFor(() => expect(log).toHaveBeenCalled())
    log.mockRestore()
})

test('listeners stop straight away, and warnings start folder monitoring', async () => {
    const callback = vi.fn()
    const stop = window.api.onImageWarning(callback)
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('page_ready', undefined))
    emit('images:warning', { message: 'one' })
    stop()
    emit('images:warning', { message: 'two' })
    expect(callback.mock.calls).toEqual([[{ message: 'one' }]])
    await vi.waitFor(() => expect(handlers.get('images:warning').size).toBe(0))
})

test('tells Rust once when the crop area has unsaved changes', () => {
    window.__cropEditorDirty = true
    window.__cropEditorDirty = true
    expect(window.__cropEditorDirty).toBe(true)
    window.__cropEditorDirty = false
    expect(invoke.mock.calls).toEqual([
        ['set_unsaved_crop_area', { unsaved: true }],
        ['set_unsaved_crop_area', { unsaved: false }]
    ])
})

test('window shortcuts work once per key press and leave other keys alone', () => {
    const press = (key, options = {}) =>
        window.dispatchEvent(new KeyboardEvent('keydown', { key, cancelable: true, ...options }))
    expect(press('F11')).toBe(false)
    press('F11', { repeat: true })
    press('m', { ctrlKey: true })
    press('W', { ctrlKey: true })
    expect(invoke.mock.calls.map(([command]) => command)).toEqual([
        'window_toggle_fullscreen',
        'window_minimize_to_taskbar',
        'window_close'
    ])
    invoke.mockClear()
    for (const [key, options] of [
        ['w'],
        ['m'],
        ['w', { ctrlKey: true, altKey: true }],
        ['z', { ctrlKey: true }]
    ])
        expect(press(key, options)).toBe(true)
    expect(invoke).not.toHaveBeenCalled()
})

test('files dragged onto the window arrive as ordinary drag events with their paths', async () => {
    document.body.innerHTML = `<main><p id="one"></p><p id="two"></p></main>`
    const [area, one, two] = ['main', '#one', '#two'].map((selector) =>
        document.querySelector(selector)
    )
    const seen = []
    for (const type of ['dragenter', 'dragover', 'dragleave', 'drop'])
        area.addEventListener(type, (event) =>
            seen.push([type, event.target.id, area.contains(event.relatedTarget)])
        )
    let dropped
    area.addEventListener('drop', (event) => {
        dropped = window.api.importImageFiles(event.dataTransfer.files)
    })
    let target = one
    document.elementFromPoint = vi.fn(() => target)
    vi.stubGlobal('devicePixelRatio', 2)
    emit('tauri://drag-enter', { paths: ['C:/pics/a.png'], position: { x: 20, y: 40 } })
    expect(document.elementFromPoint).toHaveBeenCalledWith(10, 20)
    target = two
    emit('tauri://drag-over', { position: { x: 22, y: 40 } })
    emit('tauri://drag-drop', { paths: ['C:/pics/a.png'], position: { x: 22, y: 40 } })
    expect(seen).toEqual([
        ['dragenter', 'one', false],
        ['dragover', 'one', false],
        ['dragenter', 'two', true],
        ['dragleave', 'one', true],
        ['dragover', 'two', false],
        ['dragover', 'two', false],
        ['drop', 'two', false]
    ])
    await dropped
    expect(invoke).toHaveBeenCalledWith('import_files', {
        paths: ['C:/pics/a.png'],
        clipboardNames: []
    })
    seen.length = 0
    emit('tauri://drag-enter', { paths: ['C:/pics/a.png'], position: { x: 1, y: 1 } })
    emit('tauri://drag-leave')
    expect(seen.at(-1)).toEqual(['dragleave', 'two', false])
    vi.unstubAllGlobals()
})

test('pasted files without a path are looked up by name', async () => {
    await window.api.importImageFiles([new File(['x'], 'pasted.png')])
    expect(invoke).toHaveBeenCalledWith('import_files', {
        paths: [],
        clipboardNames: ['pasted.png']
    })
})
