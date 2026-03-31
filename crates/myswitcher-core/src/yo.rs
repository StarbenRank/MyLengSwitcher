pub fn yoficate(token: &str) -> Option<&'static str> {
    match token {
        "елка" => Some("ёлка"),
        "все" => Some("всё"),
        "еще" => Some("ещё"),
        _ => None,
    }
}
