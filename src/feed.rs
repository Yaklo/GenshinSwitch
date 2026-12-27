//! Launcher art and news. A missing cover must not hide available notices.

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::{branch::Branch, net::Http};

#[derive(Debug, Serialize)]
pub struct Feed {
    pub covers: Vec<String>,
    pub banners: Vec<Banner>,
    pub posts: Vec<Post>,
    pub warning: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Banner {
    pub image: String,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct Post {
    pub kind: &'static str,
    pub title: String,
    pub url: String,
    pub date: String,
}

// Keep external navigation and image sources separate. Reject user info,
// ports and ambiguous URL spellings before the OS browser receives the link.
fn https(raw: &str, domains: &[&str]) -> bool {
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    domains.contains(&host)
        && !raw
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '\\' | '"' | '<' | '>'))
        && Url::parse(raw).is_ok_and(|url| url.host_str() == Some(host))
}

pub fn allowed_link(url: &str) -> bool {
    https(
        url,
        &[
            "www.miyoushe.com",
            "act.mihoyo.com",
            "ys.mihoyo.com",
            "www.hoyolab.com",
            "hoyo.link",
            "genshin.hoyoverse.com",
            "act.hoyoverse.com",
        ],
    )
}

fn image(value: &Value) -> Option<&str> {
    value["url"].as_str().filter(|raw| {
        https(
            raw,
            &[
                "launcher-webstatic.mihoyo.com",
                "launcher-webstatic.hoyoverse.com",
                "fastcdn.hoyoverse.com",
            ],
        )
    })
}

fn endpoint(branch: Branch, method: &str) -> Result<Url> {
    Ok(Url::parse_with_params(
        &format!("{}/{method}", branch.hyp()),
        [
            ("launcher_id", branch.launcher()),
            ("game_id", branch.game()),
            ("language", "zh-cn"),
        ],
    )?)
}

fn covers(data: &Value, branch: Branch) -> Result<Vec<String>> {
    let items = data["game_info_list"].as_array().context("缺少游戏信息")?;
    let game = items
        .iter()
        .find(|game| game["game"]["id"] == branch.game())
        .context("找不到原神封面")?;
    let mut covers = Vec::new();
    for item in game["backgrounds"].as_array().context("缺少官方封面列表")? {
        // Video entries include a static preview in the same field.
        if let Some(url) = image(&item["background"])
            && !covers.iter().any(|existing| existing == url)
        {
            covers.push(url.to_owned());
        }
    }
    ensure!(!covers.is_empty(), "暂无可用的官方封面");
    Ok(covers)
}

fn post(item: &Value) -> Option<Post> {
    let kind = match item["type"].as_str()? {
        "POST_TYPE_ACTIVITY" => "活动",
        "POST_TYPE_ANNOUNCE" => "公告",
        "POST_TYPE_INFO" => "资讯",
        _ => return None,
    };
    let title = item["title"].as_str()?.trim();
    let url = item["link"].as_str()?;
    if title.is_empty() || !allowed_link(url) {
        return None;
    }
    Some(Post {
        kind,
        title: title.into(),
        url: url.into(),
        date: item["date"].as_str().unwrap_or_default().trim().into(),
    })
}

fn news(data: &Value, branch: Branch) -> Result<(Vec<Banner>, Vec<Post>)> {
    let content = &data["content"];
    ensure!(
        content["game"]["id"] == branch.game(),
        "官方资讯的游戏标识不符"
    );
    let posts: Vec<_> = content["posts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(post)
        .collect();
    let mut banners = Vec::new();
    for row in content["banners"].as_array().into_iter().flatten() {
        let artwork = &row["image"];
        let Some(src) = image(artwork) else { continue };
        let url = artwork["link"]
            .as_str()
            .filter(|url| allowed_link(url))
            .unwrap_or_default();
        let title = row["title"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                posts
                    .iter()
                    .find(|post| post.url == url)
                    .map(|post| post.title.as_str())
            })
            .unwrap_or_default();
        banners.push(Banner {
            image: src.into(),
            url: url.into(),
            title: title.into(),
        });
    }
    ensure!(
        !posts.is_empty() || !banners.is_empty(),
        "暂无可用的官方资讯"
    );
    Ok((banners, posts))
}

fn combine(covers: Result<Vec<String>>, news: Result<(Vec<Banner>, Vec<Post>)>) -> Result<Feed> {
    let warning = match (&covers, &news) {
        (Err(a), Err(b)) => bail!("无法获取官方封面（{a}）和资讯（{b}）"),
        (Err(e), _) => Some(format!("官方封面暂不可用（{e}）")),
        (_, Err(e)) => Some(format!("官方资讯暂不可用（{e}）")),
        _ => None,
    };
    let (banners, posts) = news.unwrap_or_default();
    Ok(Feed {
        covers: covers.unwrap_or_default(),
        banners,
        posts,
        warning,
    })
}

pub async fn load(http: &Http, branch: Branch) -> Result<Feed> {
    let region = match branch {
        Branch::Cn | Branch::Bili => Branch::Cn,
        Branch::Os => Branch::Os,
    };
    let art = endpoint(region, "getAllGameBasicInfo")?;
    let content = endpoint(region, "getGameContent")?;
    let (a, b) = tokio::join!(http.data(art.as_str()), http.data(content.as_str()));
    combine(
        a.and_then(|data| covers(&data, region)),
        b.and_then(|data| news(&data, region)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn constrains_outbound_navigation_to_official_sites() {
        assert!(allowed_link("https://hoyo.link/Abc"));
        assert!(allowed_link(
            "https://act.mihoyo.com/ys/event/?a=1&b=2#/home"
        ));
        for bad in [
            "javascript:alert(1)",
            "http://www.miyoushe.com/ys/article/1",
            "https://www.miyoushe.com.example.org/",
            "https://hoyo.link@untrusted.example",
            "https://name@hoyo.link/",
            "https://hoyo.link:8080/",
            "https://hoyo.link/\n",
            "https://hoyo.link\\@example.org",
            "https://launcher-webstatic.mihoyo.com/p.png",
        ] {
            assert!(!allowed_link(bad), "{bad}");
        }
    }

    #[test]
    fn retains_only_game_specific_official_images() {
        let url = "https://launcher-webstatic.mihoyo.com/cover.webp";
        let data = json!({"game_info_list":[
            {"game":{"id":"other"},"backgrounds":[{"background":{"url":"https://fastcdn.hoyoverse.com/wrong.png"}}]},
            {"game":{"id":Branch::Cn.game()},"backgrounds":[
                {"type":"BACKGROUND_TYPE_VIDEO","background":{"url":url}},
                {"background":{"url":url}},
                {"background":{"url":"https://example.org/img.png"}}
            ]}
        ]});
        assert_eq!(covers(&data, Branch::Cn).unwrap(), [url]);
        assert!(covers(&data, Branch::Os).is_err());
    }

    #[test]
    fn preserves_available_news_and_warns_about_cover_failure() {
        let link = "https://www.miyoushe.com/ys/article/1";
        let value = json!({"content":{
            "game":{"id":Branch::Cn.game()},
            "posts":[
                {"type":"POST_TYPE_ACTIVITY","title":" A ","link":link,"date":"12/01"},
                {"type":"POST_TYPE_INFO","title":"B","link":"https://example.org/"},
                {"type":"POST_TYPE_ANNOUNCE","title":"C","link":link},
                {"type":"UNKNOWN","title":"D","link":link}
            ],
            "banners":[{"image":{"url":"https://fastcdn.hoyoverse.com/hero.png","link":link}}]
        }});
        let result = combine(Err(anyhow::anyhow!("offline")), news(&value, Branch::Cn)).unwrap();
        assert!(result.warning.is_some());
        assert_eq!(result.posts.len(), 2);
        assert_eq!(result.posts[0].kind, "活动");
        assert_eq!(result.posts[1].kind, "公告");
        assert_eq!(result.banners[0].title, "A");
        assert!(combine(covers(&value, Branch::Cn), news(&value, Branch::Os)).is_err());
    }

    #[tokio::test]
    #[ignore = "contacts official launcher news and artwork endpoints"]
    async fn live_feeds() -> Result<()> {
        let http = Http::new()?;
        for branch in [Branch::Cn, Branch::Bili, Branch::Os] {
            let feed = load(&http, branch).await?;
            assert!(feed.warning.is_none(), "{branch:?}: {:?}", feed.warning);
            assert!(!feed.posts.is_empty() && !feed.banners.is_empty() && !feed.covers.is_empty());
            eprintln!(
                "{branch:?}: {} covers, {} banners, {} posts",
                feed.covers.len(),
                feed.banners.len(),
                feed.posts.len()
            );
        }
        Ok(())
    }
}
