export const $ = id => document.getElementById(id);
export const branches = { cn: "国服官服", bili: "哔哩哔哩服", os: "国际服" };
export const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);

// A canonical Windows path may include the extended-length prefix. Keep it for IPC.
export function displayPath(path) {
    return path.replace(/^\\\\\?\\(?=[A-Z]:\\)/i, "");
}

export function requiresRecovery(error) {
    return /请先恢复|请关闭游戏后恢复/.test(error);
}

let timer;
export function notify(message) {
    const toast = $("toast");
    toast.textContent = message;
    toast.hidden = false;
    clearTimeout(timer);
    timer = setTimeout(() => { toast.hidden = true; }, 4400);
}

export function bytes(value) {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let index = 0;
    while (value >= 1024 && index < units.length - 1) {
        value /= 1024;
        index++;
    }
    return value.toFixed(index === 0 ? 0 : 2) + " " + units[index];
}
