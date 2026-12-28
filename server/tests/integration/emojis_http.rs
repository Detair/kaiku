//! Custom emoji pictures: the address in `image_url` serves the picture.

use axum::body::Body;
use axum::http::{Method, Response};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::permissions::GuildPermissions;

use super::helpers::{
    body_to_json, create_guild_with_default_role, create_test_user,
    fresh_test_app_with_s3_and_pool, generate_access_token, rustfs_available, TestApp,
};

/// A 1x1 picture in `format`.
fn picture(format: image::ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(1, 1)
        .write_to(&mut out, format)
        .expect("encode picture");
    out.into_inner()
}

async fn upload_emoji(
    app: &TestApp,
    token: &str,
    guild: Uuid,
    name: &str,
    data: &[u8],
) -> Response<Body> {
    let boundary = "----emoji";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{name}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"e.png\"\r\n\
         Content-Type: image/png\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = TestApp::request(Method::POST, &format!("/api/guilds/{guild}/emojis"))
        .header("Authorization", format!("Bearer {token}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    app.oneshot(req).await
}

/// `GET uri` the way an `<img>` does: without credentials.
async fn load(app: &TestApp, uri: &str) -> Response<Body> {
    let req = TestApp::request(Method::GET, uri)
        .body(Body::empty())
        .unwrap();
    app.oneshot(req).await
}

#[sqlx::test]
async fn image_url_serves_the_uploaded_picture_in_every_format(pool: PgPool) {
    if !rustfs_available().await {
        eprintln!("skipping: object storage not reachable");
        return;
    }
    let (app, _bucket) = fresh_test_app_with_s3_and_pool(pool.clone()).await;
    let (owner, _) = create_test_user(&pool).await;
    let guild = create_guild_with_default_role(&pool, owner, GuildPermissions::VIEW_CHANNEL).await;
    let token = generate_access_token(&app.config, owner);

    for (name, format, content_type) in [
        ("png_one", image::ImageFormat::Png, "image/png"),
        ("jpeg_one", image::ImageFormat::Jpeg, "image/jpeg"),
        ("gif_one", image::ImageFormat::Gif, "image/gif"),
        ("webp_one", image::ImageFormat::WebP, "image/webp"),
    ] {
        let data = picture(format);
        let resp = upload_emoji(&app, &token, guild, name, &data).await;
        assert_eq!(resp.status(), 200, "{name}");
        let emoji: Value = body_to_json(resp).await;
        let image_url = emoji["image_url"].as_str().expect("image_url");

        let resp = load(&app, image_url).await;
        assert_eq!(resp.status(), 200, "{name}: {image_url}");
        assert_eq!(resp.headers()["content-type"], content_type, "{name}");
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
        let served = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(served.as_ref(), data.as_slice(), "{name}");

        // Only under its own server, and only while the emoji exists.
        let id = emoji["id"].as_str().expect("id");
        let elsewhere = format!("/api/guilds/{}/emojis/{id}/image", Uuid::now_v7());
        assert_eq!(load(&app, &elsewhere).await.status(), 404);
        let req = TestApp::request(Method::DELETE, &format!("/api/guilds/{guild}/emojis/{id}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(req).await.status(), 204);
        assert_eq!(load(&app, image_url).await.status(), 404, "{name}");
    }
}

/// The picture is open; the list of a server's emojis still needs sign-in.
#[sqlx::test]
async fn the_emoji_list_stays_behind_sign_in(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner, _) = create_test_user(&pool).await;
    let guild = create_guild_with_default_role(&pool, owner, GuildPermissions::VIEW_CHANNEL).await;
    let resp = load(&app, &format!("/api/guilds/{guild}/emojis")).await;
    assert_eq!(resp.status(), 401);
}
