/** Everything the shortcuts menu lists. Each array in `keys` is one line of keys. */
export const KEYBOARD_SHORTCUTS = [
    {
        title: 'Window',
        shortcuts: [
            { keys: [['F11']], action: 'Full screen on or off' },
            { keys: [['Ctrl', 'M']], action: 'Minimize to taskbar' },
            { keys: [['Ctrl', 'W']], action: 'Close the app' }
        ]
    },
    {
        title: 'Image viewer',
        shortcuts: [
            { keys: [['←', '→'], ['Wheel']], action: 'Previous or next image' },
            { keys: [['Space']], action: 'Select the image' },
            { keys: [['Ctrl', 'C']], action: 'Copy the image' },
            { keys: [['Ctrl', 'Wheel']], action: 'Zoom' },
            { keys: [['Ctrl', '0']], action: 'Reset zoom' },
            { keys: [['Esc']], action: 'Close the viewer' }
        ]
    },
    {
        title: 'Crop area',
        shortcuts: [
            { keys: [['Ctrl', 'Z']], action: 'Undo' },
            {
                keys: [
                    ['Ctrl', 'Y'],
                    ['Ctrl', 'Shift', 'Z']
                ],
                action: 'Redo'
            },
            { keys: [['Ctrl', 'Wheel']], action: 'Zoom' },
            { keys: [['Ctrl', '0']], action: 'Reset zoom' }
        ]
    }
]

/** The window command a key press stands for, if any. */
export function getWindowCommand(event) {
    if (event.altKey || event.shiftKey || event.metaKey) return null
    if (!event.ctrlKey) return event.key === 'F11' ? 'window_toggle_fullscreen' : null
    return { m: 'window_minimize_to_taskbar', w: 'window_close' }[event.key.toLowerCase()] || null
}
