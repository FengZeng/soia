//! Application-scoped Android services. Never retain an Activity or do key store I/O on the UI thread.
use jni::{JNIEnv, JavaVM, objects::{GlobalRef, JObject, JString}};
use std::sync::OnceLock;

static SERVICES: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();

#[no_mangle]
pub extern "system" fn Java_com_soia_player_MainActivity_nativeRegisterResolver(
    env: JNIEnv<'_>, _activity: JObject<'_>, services: JObject<'_>,
) {
    if let (Ok(vm), Ok(reference)) = (env.get_java_vm(), env.new_global_ref(services)) {
        let _ = SERVICES.set((vm, reference));
    }
}

fn call<T>(f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> jni::errors::Result<T>) -> Result<T, String> {
    let fail = "resolver:keyring";
    let (vm, services) = SERVICES.get().ok_or(fail)?;
    let mut env = vm.attach_current_thread().map_err(|_| fail)?;
    env.with_local_frame(8, |env| f(env, services.as_obj())).map_err(|_| {
        let _ = env.exception_clear();
        fail.to_string()
    })
}

pub(super) async fn token(action: &'static str, key: String, value: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || call(|env, services| {
        let action = env.new_string(action)?;
        let key = env.new_string(key)?;
        let value = env.new_string(value)?;
        let result = env.call_method(services, "token",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            &[(&action).into(), (&key).into(), (&value).into()])?.l()?;
        if result.is_null() { return Ok(None); }
        let string = JString::from(result);
        let value = env.get_string(&string)?.into();
        Ok(Some(value))
    })).await.map_err(|_| "resolver:keyring".to_string())?
}

pub(super) struct Multicast;
impl Multicast {
    pub(super) fn acquire() -> Option<Self> {
        call(|env, services| env.call_method(services, "multicast", "(Z)V", &[true.into()]).map(drop))
            .map(|_| Self).ok()
    }
}

impl Drop for Multicast {
    fn drop(&mut self) {
        let _ = call(|env, services| env.call_method(services, "multicast", "(Z)V", &[false.into()]).map(drop));
    }
}
