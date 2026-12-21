# Iron Shield terminology

Iron Shield is a self-hosted launcher that shows the recent availability of configured services.

- **Service:** A configured destination shown in the launcher. A service may be monitored, disabled, or launcher-only.
- **Probe:** An availability check against a service's probe URL, or its launch URL when no separate probe URL is configured.
- **Snapshot:** A view of services and their latest retained availability. Dashboard and uptime snapshots may be filtered for a recognized Nebula peer.
- **Inventory:** The in-memory Managed Nebula host data used to match a socket peer to host tags. Inventory has a freshness limit.
- **Visibility:** Presentation filtering based on a recognized peer's host tags. It is not authorization; unknown or blocked peers and unavailable or stale inventory see all services.
- **Management API:** The versioned configuration and operations endpoints protected by a bearer token stored in a separate file.
