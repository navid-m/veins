use crate::object::{MAX_NAME_LEN, MAX_PATH_LEN};

pub fn valid_component(component: &[u8]) -> bool {
    if component.is_empty() || component.len() > MAX_NAME_LEN {
        return false;
    }
    if component == b"." || component == b".." {
        return false;
    }
    component
        .iter()
        .all(|byte| *byte != 0 && *byte != b'/')
}

pub fn valid_name(name: &[u8]) -> bool {
    valid_component(name) && !name.eq_ignore_ascii_case(b".veins")
}

pub fn valid_path(path: &[u8]) -> bool {
    if path.is_empty() || path.len() > MAX_PATH_LEN {
        return false;
    }
    if path[0] == b'/' {
        return false;
    }
    path.split(|byte| *byte == b'/').all(valid_component)
}

pub fn valid_checkout_component(component: &[u8]) -> bool {
    valid_name(component) && !component.eq_ignore_ascii_case(b".git")
}

pub fn valid_checkout_path(path: &[u8]) -> bool {
    if !valid_path(path) {
        return false;
    }
    path.split(|byte| *byte == b'/')
        .all(valid_checkout_component)
}

pub fn join(base: &[u8], name: &[u8]) -> Vec<u8> {
    if base.is_empty() {
        return name.to_vec();
    }
    let mut path = Vec::with_capacity(base.len() + 1 + name.len());
    path.extend_from_slice(base);
    path.push(b'/');
    path.extend_from_slice(name);
    path
}
