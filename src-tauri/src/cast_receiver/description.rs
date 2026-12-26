//! Discovery only. Do not advertise playback actions until the corresponding
//! control handlers and state variables exist.
use axum::body::Body;
use axum::http::{header, Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use std::convert::Infallible;

pub(super) const RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
pub(super) const SERVICES: [&str; 3] = ["AVTransport", "RenderingControl", "ConnectionManager"];
pub(super) const DESCRIPTION: &str = "/description.xml";

const SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <actionList/>
  <serviceStateTable/>
</scpd>"#;

pub(super) fn service_type(name: &str) -> String {
    format!("urn:schemas-upnp-org:service:{name}:1")
}

pub(super) fn device_xml(udn: &str, name: &str) -> String {
    let name = name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let services = SERVICES.map(|id| format!(
        "<service><serviceType>{}</serviceType><serviceId>urn:upnp-org:serviceId:{id}</serviceId>\
         <SCPDURL>/{id}/scpd.xml</SCPDURL><controlURL>/{id}/control</controlURL>\
         <eventSubURL>/{id}/event</eventSubURL></service>", service_type(id)
    )).join("");
    format!(r#"<?xml version="1.0" encoding="utf-8"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <specVersion><major>1</major><minor>0</minor></specVersion>
  <device>
    <deviceType>{RENDERER}</deviceType>
    <friendlyName>{name}</friendlyName>
    <manufacturer>Soia</manufacturer>
    <modelName>Soia</modelName>
    <UDN>{udn}</UDN>
    <serviceList>{services}</serviceList>
  </device>
</root>"#)
}

pub(super) async fn respond<B>(request: Request<B>, description: &str) -> Result<Response<Body>, Infallible> {
    let path = request.uri().path();
    let xml = if path == DESCRIPTION {
        description
    } else if SERVICES.iter().any(|id| path == format!("/{id}/scpd.xml")) {
        SCPD
    } else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let body = if request.method() == Method::HEAD { Body::empty() } else { Body::from(xml.to_owned()) };
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
        .header(header::CONTENT_LENGTH, xml.len())
        .body(body).expect("static XML response headers"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn description_links_only_to_three_read_only_service_documents() {
        let xml = device_xml("uuid:test", "客厅 <A> & B");
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let text = |tag| doc.descendants().find(|n| n.has_tag_name(tag)).unwrap().text().unwrap();
        assert_eq!(text("deviceType"), RENDERER);
        assert_eq!(text("friendlyName"), "客厅 <A> & B");
        assert_eq!(text("UDN"), "uuid:test");
        let urls: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("SCPDURL")).collect();
        assert_eq!(urls.len(), SERVICES.len());
        for url in urls {
            let req = Request::get(url.text().unwrap()).body(()).unwrap();
            let res = respond(req, &xml).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            let scpd = roxmltree::Document::parse(std::str::from_utf8(&body).unwrap()).unwrap();
            assert!(!scpd.descendants().any(|n| n.has_tag_name("action")));
        }
        assert!(!xml.contains("streamsVersion"));
        for path in ["/AVTransport/control", "/stream", "/cast/t/media", "/mpv/command"] {
            let req = Request::post(path).body(()).unwrap();
            assert_eq!(respond(req, &xml).await.unwrap().status(), StatusCode::NOT_FOUND);
        }
    }
}
