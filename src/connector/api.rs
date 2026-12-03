pub mod catalog;
pub mod sparklines;

const ORIGIN: &str = "https://api.flowsurface.com";
const DATA_ORIGIN: &str = "https://data.flowsurface.com";

async fn read_bounded(response: &mut reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err("Server response exceeds the allowed size".to_owned());
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err("Server response exceeds the allowed size".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
