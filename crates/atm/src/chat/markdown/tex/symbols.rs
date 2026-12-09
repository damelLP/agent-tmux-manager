//! The complete command and Unicode script vocabulary beyond the structural commands in `tex`.

use super::{Class::*, Mark, Node};

pub(super) fn command(name: &str) -> Option<Node> {
    let mark = match name {
        "alpha" => Mark(Ord, 'α'),
        "Alpha" => Mark(Ord, 'Α'),
        "beta" => Mark(Ord, 'β'),
        "Beta" => Mark(Ord, 'Β'),
        "gamma" => Mark(Ord, 'γ'),
        "Gamma" => Mark(Ord, 'Γ'),
        "delta" => Mark(Ord, 'δ'),
        "Delta" => Mark(Ord, 'Δ'),
        "epsilon" | "varepsilon" => Mark(Ord, 'ε'),
        "Epsilon" => Mark(Ord, 'Ε'),
        "zeta" => Mark(Ord, 'ζ'),
        "Zeta" => Mark(Ord, 'Ζ'),
        "eta" => Mark(Ord, 'η'),
        "Eta" => Mark(Ord, 'Η'),
        "theta" | "vartheta" => Mark(Ord, 'θ'),
        "Theta" => Mark(Ord, 'Θ'),
        "iota" => Mark(Ord, 'ι'),
        "Iota" => Mark(Ord, 'Ι'),
        "kappa" => Mark(Ord, 'κ'),
        "Kappa" => Mark(Ord, 'Κ'),
        "lambda" => Mark(Ord, 'λ'),
        "Lambda" => Mark(Ord, 'Λ'),
        "mu" => Mark(Ord, 'μ'),
        "Mu" => Mark(Ord, 'Μ'),
        "nu" => Mark(Ord, 'ν'),
        "Nu" => Mark(Ord, 'Ν'),
        "xi" => Mark(Ord, 'ξ'),
        "Xi" => Mark(Ord, 'Ξ'),
        "omicron" => Mark(Ord, 'ο'),
        "Omicron" => Mark(Ord, 'Ο'),
        "pi" => Mark(Ord, 'π'),
        "Pi" => Mark(Ord, 'Π'),
        "rho" => Mark(Ord, 'ρ'),
        "Rho" => Mark(Ord, 'Ρ'),
        "sigma" => Mark(Ord, 'σ'),
        "Sigma" => Mark(Ord, 'Σ'),
        "tau" => Mark(Ord, 'τ'),
        "Tau" => Mark(Ord, 'Τ'),
        "upsilon" => Mark(Ord, 'υ'),
        "Upsilon" => Mark(Ord, 'Υ'),
        "phi" | "varphi" => Mark(Ord, 'φ'),
        "Phi" => Mark(Ord, 'Φ'),
        "chi" => Mark(Ord, 'χ'),
        "Chi" => Mark(Ord, 'Χ'),
        "psi" => Mark(Ord, 'ψ'),
        "Psi" => Mark(Ord, 'Ψ'),
        "omega" => Mark(Ord, 'ω'),
        "Omega" => Mark(Ord, 'Ω'),
        "infty" => Mark(Ord, '∞'),
        "partial" => Mark(Ord, '∂'),
        "nabla" => Mark(Ord, '∇'),
        "emptyset" | "varnothing" => Mark(Ord, '∅'),
        "forall" => Mark(Ord, '∀'),
        "exists" => Mark(Ord, '∃'),
        "neg" | "lnot" => Mark(Ord, '¬'),
        "angle" => Mark(Ord, '∠'),
        "ell" => Mark(Ord, 'ℓ'),
        "hbar" => Mark(Ord, 'ℏ'),
        "prime" => Mark(Ord, '′'),
        "dagger" => Mark(Ord, '†'),
        "top" => Mark(Ord, '⊤'),
        "cdots" => Mark(Ord, '⋯'),
        "ldots" | "dots" => Mark(Ord, '…'),
        "lVert" | "rVert" => Mark(Ord, '‖'),
        "lvert" | "rvert" | "vert" => Mark(Ord, '|'),
        "le" | "leq" => Mark(Rel, '≤'),
        "ge" | "geq" => Mark(Rel, '≥'),
        "ne" | "neq" => Mark(Rel, '≠'),
        "approx" => Mark(Rel, '≈'),
        "equiv" => Mark(Rel, '≡'),
        "sim" => Mark(Rel, '∼'),
        "propto" => Mark(Rel, '∝'),
        "ll" => Mark(Rel, '≪'),
        "gg" => Mark(Rel, '≫'),
        "to" | "rightarrow" => Mark(Rel, '→'),
        "leftarrow" | "gets" => Mark(Rel, '←'),
        "leftrightarrow" => Mark(Rel, '↔'),
        "Rightarrow" | "implies" => Mark(Rel, '⇒'),
        "Leftarrow" => Mark(Rel, '⇐'),
        "Leftrightarrow" | "iff" => Mark(Rel, '⇔'),
        "mapsto" => Mark(Rel, '↦'),
        "in" => Mark(Rel, '∈'),
        "notin" => Mark(Rel, '∉'),
        "subset" => Mark(Rel, '⊂'),
        "subseteq" => Mark(Rel, '⊆'),
        "supset" => Mark(Rel, '⊃'),
        "supseteq" => Mark(Rel, '⊇'),
        "perp" => Mark(Rel, '⊥'),
        "parallel" => Mark(Rel, '∥'),
        "mid" => Mark(Rel, '|'),
        "times" => Mark(Bin, '×'),
        "cdot" => Mark(Bin, '·'),
        "div" => Mark(Bin, '÷'),
        "pm" => Mark(Bin, '±'),
        "mp" => Mark(Bin, '∓'),
        "circ" => Mark(Bin, '∘'),
        "oplus" => Mark(Bin, '⊕'),
        "otimes" => Mark(Bin, '⊗'),
        "cup" => Mark(Bin, '∪'),
        "cap" => Mark(Bin, '∩'),
        "setminus" => Mark(Bin, '∖'),
        "land" | "wedge" => Mark(Bin, '∧'),
        "lor" | "vee" => Mark(Bin, '∨'),
        "sum" => Mark(Op, '∑'),
        "prod" => Mark(Op, '∏'),
        "int" => Mark(Op, '∫'),
        "oint" => Mark(Op, '∮'),
        "langle" => Mark(Open, '⟨'),
        "lfloor" => Mark(Open, '⌊'),
        "lceil" => Mark(Open, '⌈'),
        "rangle" => Mark(Close, '⟩'),
        "rfloor" => Mark(Close, '⌋'),
        "rceil" => Mark(Close, '⌉'),
        _ => return Some(Node::Operator(function(name)?)),
    };
    Some(Node::Symbol(mark))
}

fn function(name: &str) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "sin", "cos", "tan", "cot", "sec", "csc", "arcsin", "arccos", "arctan", "sinh", "cosh",
        "tanh", "log", "ln", "lg", "exp", "lim", "limsup", "liminf", "max", "min", "sup", "inf",
        "arg", "det", "dim", "ker", "deg", "gcd", "Pr",
    ];
    NAMES.iter().copied().find(|&known| known == name)
}

pub(super) fn capital(c: char, blackboard: bool) -> Option<char> {
    let alphabet = if blackboard {
        "𝔸𝔹ℂ𝔻𝔼𝔽𝔾ℍ𝕀𝕁𝕂𝕃𝕄ℕ𝕆ℙℚℝ𝕊𝕋𝕌𝕍𝕎𝕏𝕐ℤ"
    } else {
        "𝒜ℬ𝒞𝒟ℰℱ𝒢ℋℐ𝒥𝒦ℒℳ𝒩𝒪𝒫𝒬ℛ𝒮𝒯𝒰𝒱𝒲𝒳𝒴𝒵"
    };
    ('A'..='Z')
        .zip(alphabet.chars())
        .find_map(|(letter, drawn)| (letter == c).then_some(drawn))
}

pub(super) fn script(c: char, super_: bool) -> Option<char> {
    let (chars, scripts) = if super_ {
        (
            "0123456789+-=()abcdefghijklmnoprstuvwxyzABDEGHIJKLMNOPRTUVWβγδθεφχ",
            "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼⁽⁾ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻᴬᴮᴰᴱᴳᴴᴵᴶᴷᴸᴹᴺᴼᴾᴿᵀᵁⱽᵂᵝᵞᵟᶿᵋᵠᵡ",
        )
    } else {
        (
            "0123456789+-=()aehijklmnoprstuvxβγρφχ",
            "₀₁₂₃₄₅₆₇₈₉₊₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓᵦᵧᵨᵩᵪ",
        )
    };
    chars
        .chars()
        .zip(scripts.chars())
        .find_map(|(from, to)| (from == c).then_some(to))
}
