//! 诊断探针：直接跑 candle Qwen3 GGUF，打印 token 流（不部署，排查用）
use candle_core::{DType, Tensor};
use candle_core::quantized::gguf_file;
use candle_transformers::models::quantized_qwen3::ModelWeights;

fn main() {
    // T11去硬编码机器路径：ST_LLMPROBE_DIR 显式指定 >
    // ST_HOME/models/qwen3-4b（与内核 data_file 同根）> cwd 兼容两种跑法（仓根=data/，
    // desktop/=../data/，与 cli eval.rs model_fingerprint 同款推导链）。
    let dir = std::env::var("ST_LLMPROBE_DIR").ok()
        .or_else(|| std::env::var("ST_HOME").ok().map(|h| format!("{h}/models/qwen3-4b")))
        .or_else(|| ["data", "../data"].iter()
            .map(|c| format!("{c}/models/qwen3-4b"))
            .find(|p| std::path::Path::new(p).exists()))
        .unwrap_or_else(|| "data/models/qwen3-4b".into());
    // Metal 设备仅 macOS（与 local_llm.rs 同款门控）；非 macOS 纯 CPU 探针
    #[cfg(target_os = "macos")]
    let device = candle_core::Device::new_metal(0).unwrap_or(candle_core::Device::Cpu);
    #[cfg(not(target_os = "macos"))]
    let device = candle_core::Device::Cpu;
    println!("device={:?}", device);
    let mut reader = std::io::BufReader::new(
        std::fs::File::open(format!("{dir}/model.gguf")).expect("gguf"));
    let ct = gguf_file::Content::read(&mut reader).expect("content");
    let mut model = ModelWeights::from_gguf(ct, &mut reader, &device).expect("weights");
    let tokenizer = tokenizers::Tokenizer::from_file(format!("{dir}/tokenizer.json")).expect("tok");
    let eos = tokenizer.get_vocab(true).get("<|im_end|>").copied().unwrap();
    println!("eos_id={eos} vocab={}", tokenizer.get_vocab(false).len());
    let prompt = "<|im_start|>user\n1+1 等于几？直接回答数字。<|im_end|>\n<|im_start|>assistant\n";
    let ids = tokenizer.encode(prompt, true).expect("encode").get_ids().to_vec();
    println!("prompt_ids={} head={:?}", ids.len(), &ids[..ids.len().min(6)]);
    let mut tokens = ids.clone();
    let mut index_pos = 0usize;
    let mut generated = Vec::new();
    for step in 0..24 {
        let ctxt: &[u32] = if index_pos == 0 { &tokens } else { &tokens[tokens.len()-1..] };
        let input = Tensor::new(ctxt, &device).unwrap().unsqueeze(0).unwrap();
        let logits = model.forward(&input, index_pos).expect("forward");
        let l2 = logits.squeeze(0).unwrap().to_dtype(DType::F32).unwrap();
        let dims = l2.dims().to_vec();
        let flat = l2.reshape((l2.elem_count(),)).unwrap();
        let next = l2.argmax(candle_core::D::Minus1).unwrap().to_scalar::<u32>().unwrap();
        println!("step={step} logits_dims={dims:?} elems={} next={next}", flat.elem_count());
        index_pos += ctxt.len();
        if next == eos { println!("→ EOS"); break; }
        tokens.push(next); generated.push(next);
        if let Some(t) = tokenizer.id_to_token(next) { println!("   token={t:?}"); }
    }
    println!("decoded={:?}", tokenizer.decode(&generated, false));
}
