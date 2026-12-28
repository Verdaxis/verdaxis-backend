use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct CurrentActor {
    pub id: Uuid,
    pub organization_id: Option<Uuid>,
    pub role: Option<String>,
    pub email_verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserLockMode {
    Share,
    Update,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedRequest {
    method: String,
    route_template: String,
    support_context_present: bool,
}

impl AuthenticatedRequest {
    pub fn new(method: &str, route_template: &str, support_context_present: bool) -> Self {
        Self {
            method: method.to_owned(),
            route_template: route_template.to_owned(),
            support_context_present,
        }
    }
    /// Apply the compliance read deadlines before taking the current-user lock.
    pub fn scoped_read_timeouts(&self) -> bool {
        matches!(
            (self.method.as_str(), self.route_template.as_str()),
            ("GET", "/api/compliance/fleet")
                | ("GET", "/api/compliance/vessels/{vessel_id}/score")
                | ("POST", "/api/compliance/scenario")
                | ("POST", "/api/compliance/pricing-overlay")
        )
    }

    pub(crate) fn route_template(&self) -> &str {
        &self.route_template
    }

    pub fn lock_mode(&self) -> UserLockMode {
        // Every sign-in posts the default watchlist beside the trade reads. The
        // summary is slow, so an exclusive lock would make those reads time out.
        // A unique index keeps one default per user, so a shared lock is enough.
        let ensures_default_watchlist =
            self.method == "POST" && self.route_template == "/api/watchlists/me";
        if ensures_default_watchlist && !self.support_context_present {
            return UserLockMode::Share;
        }
        if self.method == "GET"
            && !self.support_context_present
            && matches!(
                self.route_template.as_str(),
                "/api/notifications"
                    | "/api/notifications/unread-count"
                    | "/api/orderbook/my"
                    | "/api/orderbook/my/latest-ask-template"
                    | "/api/users/me/preferences"
                    | "/api/watchlists"
                    | "/api/watchlists/{watchlist_id}"
                    | "/api/watchlists/{watchlist_id}/events"
            )
        {
            UserLockMode::Share
        } else {
            UserLockMode::Update
        }
    }
}
