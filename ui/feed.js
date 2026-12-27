import { $, invoke, notify } from "./common.js";

let revision = 0;
let family;
let covers = [];
let coverIndex = 0;
let coverRequest = 0;
let banners = [];
let slide = 0;
let posts = [];
let category = "公告";
let message = "正在获取官方资讯…";
const tabs = document.querySelectorAll(".tabs button");

function open(url) {
    if (url) invoke("open_link", { url }).catch(notify);
}

function preference(url) {
    // WebView storage may be unavailable. Only restore URLs present in this feed.
    const key = "official-cover-" + family;
    try {
        if (url) localStorage.setItem(key, url);
        return localStorage.getItem(key);
    } catch {
        return null;
    }
}

async function showCover(index, automatic) {
    const request = ++coverRequest;
    $("cover").disabled = true;
    for (let step = 0; step < covers.length; step++) {
        const selected = (index + step) % covers.length;
        const image = new Image();
        image.alt = "";
        image.src = covers[selected];
        try {
            await image.decode();
        } catch {
            if (request !== coverRequest) return;
            continue;
        }
        if (request !== coverRequest) return;
        $("backdrop").replaceChildren(image);
        $("cover").disabled = covers.length < 2;
        coverIndex = selected;
        if (!automatic) preference(covers[selected]);
        if (step && !automatic) notify("部分封面无法加载，已跳过");
        return;
    }
    if (covers.length) notify("官方封面加载失败，请稍后刷新");
}

$("cover").onclick = () => showCover(coverIndex + 1, false);

function showSlide(index) {
    if (!banners.length) return;
    slide = (index + banners.length) % banners.length;
    const { image, title, url } = banners[slide];
    const banner = $("banner");
    const picture = new Image();
    picture.alt = "";
    picture.onerror = () => {
        if (picture.parentNode !== banner) return;
        picture.remove();
        $("missing").textContent = "横幅暂时无法显示";
    };
    $("missing").textContent = "正在加载横幅…";
    banner.querySelector("img")?.remove();
    banner.append(picture);
    picture.src = image;
    banner.disabled = !url;
    banner.title = title || (url ? "打开官方活动页面" : "官方活动");
    banner.setAttribute("aria-label", banner.title);
    banner.onclick = () => open(url);
    [...$("dots").children].forEach((dot, i) => dot.setAttribute("aria-pressed", i === slide));
}

function renderBanners(items) {
    banners = items;
    $("slides").hidden = items.length === 0;
    $("prev").hidden = $("next").hidden = $("dots").hidden = items.length < 2;
    $("dots").replaceChildren(...items.map((_, index) => {
        const button = document.createElement("button");
        button.setAttribute("aria-label", "第 " + (index + 1) + " 张横幅");
        button.onclick = () => showSlide(index);
        return button;
    }));
    showSlide(0);
}

$("prev").onclick = () => showSlide(slide - 1);
$("next").onclick = () => showSlide(slide + 1);
setInterval(() => {
    if (document.hidden || document.querySelector("dialog[open]")) return;
    if (banners.length < 2 || $("slides").matches(":hover, :focus-within")) return;
    if (!window.matchMedia("(prefers-reduced-motion: reduce)").matches) showSlide(slide + 1);
}, 6000);

function renderPosts() {
    for (const tab of tabs) tab.setAttribute("aria-pressed", tab.textContent === category);
    const list = $("posts");
    list.replaceChildren();
    list.scrollTop = 0;
    for (const post of posts) {
        if (post.kind !== category) continue;
        const item = document.createElement("button");
        item.onclick = () => open(post.url);
        item.title = post.title;
        const title = document.createElement("span");
        title.textContent = post.title;
        const date = document.createElement("time");
        date.textContent = post.date;
        item.append(title, date);
        list.append(item);
    }
    if (!list.childElementCount) {
        const hint = document.createElement("p");
        hint.textContent = message || "暂时没有" + category;
        list.append(hint);
    }
}
for (const tab of tabs) {
    tab.onclick = () => {
        category = tab.textContent;
        renderPosts();
    };
}

export async function refreshFeed(branch) {
    const current = ++revision;
    ++coverRequest;
    $("cover").disabled = true;
    if (family !== branch) {
        family = branch;
        posts = covers = [];
        message = "正在获取官方资讯…";
        renderPosts();
        renderBanners([]);
        $("backdrop").replaceChildren();
    }
    try {
        const data = await invoke("feed", { branch });
        if (current !== revision) return;
        if (data.warning) notify(data.warning);
        message = data.posts.length ? "" : data.warning;
        posts = data.posts;
        renderPosts();
        renderBanners(data.banners);
        covers = [...new Set(data.covers)];
        showCover(Math.max(0, covers.indexOf(preference())), true);
    } catch (error) {
        if (current !== revision) return;
        message = "官方资讯暂时无法加载，请稍后刷新";
        $("cover").disabled = covers.length < 2;
        renderPosts();
        notify("资讯刷新失败 · " + error);
    }
}
