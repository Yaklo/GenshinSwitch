import { $, notify } from "./common.js";

export function setupWindow() {
    const bar = $("titlebar");
    const maximize = $("maximize");
    const quit = $("quit");
    const appWindow = window.__TAURI__.window.getCurrentWindow();

    // A modal makes everything outside it inert. Keep one set of controls
    // in the active top layer, including during long transfers.
    function placeControls() {
        const dialog = document.querySelector("dialog[open]");
        if (dialog && bar.parentNode !== dialog) dialog.append(bar);
        if (!dialog && bar.parentNode !== document.body) $("backdrop").after(bar);
        quit.disabled = dialog === $("flow") && !$("busy").hidden;
        quit.title = quit.disabled ? "任务进行中，请等待完成或取消任务" : "关闭窗口";
    }
    const observer = new MutationObserver(placeControls);
    for (const dialog of document.querySelectorAll("dialog")) {
        observer.observe(dialog, { attributeFilter: ["open"] });
    }
    observer.observe($("busy"), { attributeFilter: ["hidden"] });

    async function syncMaximize() {
        const maximized = await appWindow.isMaximized();
        maximize.classList.toggle("maximized", maximized);
        maximize.title = maximized ? "还原" : "最大化";
        maximize.setAttribute("aria-label", maximize.title);
    }
    const report = error => notify("窗口操作失败，" + error);
    $("minimize").onclick = () => appWindow.minimize().catch(report);
    maximize.onclick = () => appWindow.toggleMaximize().then(syncMaximize).catch(report);
    // Use close rather than destroy so Rust can prevent closing mid-commit.
    quit.onclick = () => appWindow.close().catch(report);

    // Double-clicks on the drag region and Windows shortcuts bypass the button.
    let timer;
    window.addEventListener("resize", () => {
        clearTimeout(timer);
        timer = setTimeout(() => syncMaximize().catch(report), 80);
    });
    syncMaximize().catch(report);
}
