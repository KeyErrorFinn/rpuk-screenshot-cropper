// `window.api`: the only way the interface reaches the system. Each function calls a Rust command in
// `src-tauri/src/commands.rs`. Imported before React, so that it is there for the first render.
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getWindowCommand } from '@renderer/lib/keyboardShortcuts'

const call = async (command, args) => {
    try {
        return await invoke(command, args)
    } catch (error) {
        throw error instanceof Error
            ? error
            : new Error(typeof error === 'string' ? error : 'The request failed')
    }
}
const send = (command, args) => {
    call(command, args).catch((error) => console.error(`${command} failed`, error))
}
const bytes = async (command, args) => new Uint8Array(await call(command, args))
const withDates = async (request) =>
    (await request).map((image) => ({ ...image, modified: new Date(image.modified) }))

// Returns the function that stops listening straight away, like the interface expects.
const subscribe = (event, callback) => {
    let active = true
    const listening = listen(event, ({ payload }) => {
        if (active) callback(payload)
    })
    listening.catch((error) => console.error(`Could not listen for ${event}`, error))
    return Object.assign(
        () => {
            active = false
            listening.then(
                (stop) => stop(),
                () => {}
            )
        },
        { ready: listening }
    )
}

window.api = {
    minimize: () => send('window_minimize'),
    maximize: () => send('window_maximize'),
    close: () => send('window_close'),
    setFullscreen: (enabled) => send('window_fullscreen', { enabled }),
    onWindowMaximize: (callback) => subscribe('window:maximized', () => callback()),
    onWindowRestore: (callback) => subscribe('window:restored', () => callback()),
    onSourceFolderChanged: (callback) => subscribe('images:source-changed', callback),
    onCroppedFolderChanged: (callback) => subscribe('images:cropped-changed', callback),
    onImageWarning: (callback) => {
        const stop = subscribe('images:warning', callback)
        // Folder monitoring starts now, so that its first warnings are not missed.
        stop.ready.then(
            () => send('page_ready'),
            () => {}
        )
        return stop
    },
    onOperationProgress: (callback) => subscribe('operations:progress', callback),
    onSettingsChanged: (callback) => subscribe('settings:changed', callback),

    selectFolder: async () => (await call('select_folder'))[0],
    getFolderHealth: () => call('get_folder_health'),
    exportDiagnostics: () => call('export_diagnostics'),
    getAppVersion: () => call('get_app_version'),

    getSettings: async () => (await call('get_settings'))[0],
    setSettings: (value) => call('set_settings', { value }),
    getPreference: async (key) => (await call('get_preference', { key }))[0],
    setPreference: (key, value) => call('set_preference', { key, value }),

    getScreenshots: (inputPath) => withDates(call('get_screenshots', { inputPath })),
    importImageFiles: (files) => {
        const items = Array.from(files || [])
        return call('import_files', {
            paths: items.map((file) => file.path).filter(Boolean),
            clipboardNames: items
                .filter((file) => !file.path)
                .map((file) => file.name)
                .filter(Boolean)
        })
    },
    importClipboardImage: () => call('import_clipboard'),
    getSourceThumbnail: (inputPath, filename) =>
        bytes('get_source_thumbnail', { inputPath, filename }),
    getCroppedFolders: (outputPath) => call('get_cropped_folders', { outputPath }),
    getFolderImages: (outputPath, folderName) =>
        withDates(call('get_folder_images', { outputPath, folderName })),
    getCroppedThumbnail: (outputPath, folderName, filename) =>
        bytes('get_cropped_thumbnail', { outputPath, folderName, filename }),
    getSourceImage: (inputPath, filename) => bytes('get_source_image', { inputPath, filename }),
    getCroppedImage: (outputPath, folderName, filename) =>
        bytes('get_cropped_image', { outputPath, folderName, filename }),
    uploadToGyazo: (outputPath, accessToken, selectedImages) =>
        call('upload_to_gyazo', {
            outputPath,
            accessToken: accessToken ?? '',
            selectedImages: selectedImages ?? []
        }),
    getPendingUpload: () => call('get_pending_upload'),
    cancelUpload: () => call('cancel_upload'),
    undoLastCrop: () => call('undo_last_crop'),
    getCropBatches: () => call('get_crop_batches'),
    undoCropBatch: (id) => call('undo_crop_batch', { id }),
    toggleFavourite: (outputPath, folderName, filename) =>
        call('toggle_favourite', { outputPath, folderName, filename }),
    setImageTags: (outputPath, folderName, filename, tags) =>
        call('set_image_tags', { outputPath, folderName, filename, tags }),
    deleteCroppedImages: (outputPath, images) =>
        call('delete_cropped_images', { outputPath, images }),
    copyText: (text) => send('copy_text', { text }),
    openCroppedFolder: (outputPath, folderName) =>
        send('open_cropped_folder', { outputPath, folderName }),
    copySourceImage: (inputPath, filename) => send('copy_source_image', { inputPath, filename }),
    copyCroppedImage: (outputPath, folderName, filename) =>
        send('copy_cropped_image', { outputPath, folderName, filename }),

    cropScreenshots: (
        inputPath,
        outputPath,
        keepOriginalImage,
        screenshotFilenames,
        cropConfiguration
    ) =>
        call('crop_screenshots', {
            inputPath,
            outputPath,
            keepOriginalImage,
            screenshotFilenames,
            cropConfiguration
        })
}

// The crop-area page keeps this flag. Rust needs it too, to ask before the window closes.
let cropEditorDirty = false
Object.defineProperty(window, '__cropEditorDirty', {
    configurable: true,
    get: () => cropEditorDirty,
    set: (dirty) => {
        if (cropEditorDirty !== Boolean(dirty))
            send('set_unsaved_crop_area', { unsaved: Boolean(dirty) })
        cropEditorDirty = Boolean(dirty)
    }
})

// The window shortcuts that Electron's own menu had.
window.addEventListener('keydown', (event) => {
    const command = getWindowCommand(event)
    if (!command) return
    event.preventDefault()
    if (!event.repeat) send(command)
})

// Electron had no right-click menu either. Text fields keep theirs out as well, as before.
window.addEventListener('contextmenu', (event) => event.preventDefault())

// Tauri reports files dragged onto the window itself, because the page may not see their paths. They are passed on as
// ordinary drag events at the same place, so that drop areas work as usual.
let dragTarget = null
let dragPaths = []
const dispatchDrag = (type, target, relatedTarget = null) => {
    if (!target) return
    const event = new MouseEvent(type, { bubbles: true, cancelable: true, relatedTarget })
    const files = dragPaths.map((path) => ({ path, name: path.split(/[\\/]/).pop() }))
    Object.defineProperty(event, 'dataTransfer', {
        value: { files, types: ['Files'], items: [], dropEffect: 'copy' }
    })
    target.dispatchEvent(event)
}
const dragTo = ({ x, y }) => {
    const target =
        document.elementFromPoint(x / window.devicePixelRatio, y / window.devicePixelRatio) ||
        document.body
    if (target !== dragTarget) {
        const previous = dragTarget
        dragTarget = target
        dispatchDrag('dragenter', target, previous)
        dispatchDrag('dragleave', previous, target)
    }
    dispatchDrag('dragover', target)
}
const endDrag = (type) => {
    dispatchDrag(type, dragTarget)
    dragTarget = null
    dragPaths = []
}
subscribe('tauri://drag-enter', ({ paths, position }) => {
    dragPaths = paths
    if (paths.length) dragTo(position)
})
subscribe('tauri://drag-over', ({ position }) => {
    if (dragPaths.length) dragTo(position)
})
subscribe('tauri://drag-drop', ({ paths, position }) => {
    if (!paths.length) return
    dragPaths = paths
    dragTo(position)
    endDrag('drop')
})
subscribe('tauri://drag-leave', () => endDrag('dragleave'))
