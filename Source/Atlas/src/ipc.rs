use serde_json::{Value,json};
pub const MAX_PROFILE_BYTES:usize=8*1024*1024;
const MAX_COMMAND_BYTES:usize=65_536;
// JSON can escape a byte as six ASCII characters. The decoded profile is
// still limited to 8 MiB; only that operation gets a larger wire allowance.
pub fn decode(body:&str)->Result<Value,Value> {
    let fail=|id:Value,message:&str|json!({"id":id,"ok":false,"error":message});
    if body.len()>6*MAX_PROFILE_BYTES+MAX_COMMAND_BYTES {
        return Err(fail(Value::Null,"Сообщение превышает допустимый размер."));
    }
    let value:Value=serde_json::from_str(body).map_err(|_|fail(Value::Null,"Некорректное сообщение интерфейса."))?;
    if value.as_str().is_some_and(|s|matches!(s,"ui-ready"|"minimize"|"maximize"|"restore"|"drag"|"elevate"|"close"|"exit")) {return Ok(value);}
    if !value.is_object() {return Err(fail(Value::Null,"Некорректное сообщение интерфейса."));}
    let id=value["id"].clone();
    if value["op"]=="subscription_save" {
        let input=value["url"].as_str().ok_or_else(||fail(id.clone(),"Вставь ссылку или текст профиля."))?;
        if input.len()>MAX_PROFILE_BYTES {return Err(fail(id,"Профиль превышает допустимый размер 8 МБ."));}
    } else if body.len()>MAX_COMMAND_BYTES {return Err(fail(id,"Слишком большое сообщение интерфейса."));}
    Ok(value)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_window_commands_are_preserved() {
        for command in ["ui-ready","minimize","maximize","restore","drag","elevate","close","exit"] {
            assert_eq!(decode(&json!(command).to_string()).unwrap(),command);
        }
        assert!(decode("\"unknown\"").is_err());
    }
    #[test]
    fn large_profiles_are_accepted_and_errors_keep_the_request_id() {
        let payload="x".repeat(90_000);
        assert_eq!(decode(&json!({"id":17,"op":"subscription_save","url":payload}).to_string()).unwrap()["url"],payload);
        let error=decode(&json!({"id":18,"op":"state","url":payload}).to_string()).unwrap_err();assert_eq!(error["id"],18);
        let error=decode(&json!({"id":19,"op":"subscription_save","url":"я".repeat(MAX_PROFILE_BYTES/2+1)}).to_string()).unwrap_err();assert_eq!(error["id"],19);
        let escaped="\t".repeat(MAX_PROFILE_BYTES);
        assert!(decode(&json!({"id":20,"op":"subscription_save","url":escaped}).to_string()).is_ok());
        assert!(decode("[]").is_err());assert!(decode("broken").is_err());
    }
}
