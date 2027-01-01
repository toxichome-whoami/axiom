/*
 * HTTP handlers for blob maintenance: integrity scrubbing and expiry sweeps.
 * Owned by: crates/blob
 */

use super::*;

/// Administrative handler performing storage-wide cryptographic integrity audit.
pub async fn scrub_blobs_handler(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.manage").await?;

    let engine = get_blob_engine()?;
    let (verified, corrupted) = engine.scrub_all().await.map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": {
            "verified_blobs": verified,
            "corrupted_blobs": corrupted,
        },
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler triggering automatic cleanup of expired objects (TTL sweep).
pub async fn sweep_expired_handler(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.manage").await?;

    let engine = get_blob_engine()?;
    let count = engine.sweep_expired().await.map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": {
            "swept_objects": count,
        },
        "error": serde_json::Value::Null
    })))
}
