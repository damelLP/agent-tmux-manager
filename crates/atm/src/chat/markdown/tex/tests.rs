use super::*;

fn draws(cases: &[(&str, &str)]) {
    for &(source, expected) in cases {
        let result = draw(source).unwrap_or_else(|| panic!("did not draw {source}"));
        assert_eq!(result.rows.len(), 1, "{source}");
        let row: String = result.rows[0].iter().map(|(c, _)| c).collect();
        assert_eq!(row, expected, "{source}");
        assert_eq!(result.middle, 0);
        assert_eq!(result.width, width(expected));
    }
}

#[test]
fn classes_not_source_spaces_determine_spacing() {
    draws(&[
        (r"f ( x ) = x ^ 2", "f(x) = x²"),
        (r"f(x)=x^2", "f(x) = x²"),
        (r"\partial V\propto 2 \pi r", "∂V ∝ 2πr"),
        (r"A\subseteq B\iff a\in B", "A ⊆ B ⇔ a ∈ B"),
        (r"x : = a\times b\neq y", "x := a × b ≠ y"),
        (r"\lambda x/\lVert A\rVert_2", "λx/‖A‖₂"),
        (
            r"\Gamma\Delta\Theta\Omega \epsilon\varepsilon\phi\varphi\theta\vartheta",
            "ΓΔΘΩεεφφθθ",
        ),
        (
            r"a\langle b\rangle\lfloor x\rfloor\lceil y\rceil\{z\}",
            "a⟨b⟩⌊x⌋⌈y⌉{z}",
        ),
        (r"f(x,y;z)=1,000.5", "f(x, y; z) = 1,000.5"),
        (r"a\,\;\:\ ~\quad\qquad b\!c", "a bc"),
        (r"\quad x + \qquad y\,", "x + y"),
        (
            r"\left. x\right. + \displaystyle\Bigl[ \textstyle y \bigr]",
            "x + [y]",
        ),
        (r"\sum\limits_{i=1}^n x_i", "∑ᵢ₌₁ⁿ xᵢ"),
    ]);
}

#[test]
fn a_binary_operator_is_a_sign_without_two_operands() {
    draws(&[
        (r"-x+(-1)=-2", "-x + (-1) = -2"),
        (r"(x+),-y", "(x+), -y"),
        (r"x\cdot-y", "x · -y"),
        (r"x+ = y-", "x+ = y-"),
        (r"\sin-x", "sin-x"),
        (r"x=\, -y", "x = -y"),
    ]);
}

#[test]
fn functions_space_by_neighbour_and_keep_the_space_in_compact_arguments() {
    draws(&[
        (r"2\sin x=2\sin(x)", "2 sin x = 2 sin(x)"),
        (r"(a)\sin\cos x", "(a) sin cos x"),
        (r"\operatorname{rank} A", "rank A"),
        (
            r"\lim_{x \to 0} \frac{\sin x}{x} = 1",
            "lim_(x→0) (sin x)/x = 1",
        ),
        (r"\int_0^1 f(x)\,dx", "∫₀¹ f(x) dx"),
    ]);
}

#[test]
fn groups_and_typefaces_keep_text_and_bold() {
    draws(&[
        (
            r"{a}{b} + \text{two  words\$} \textrm{and more} \textit{in italics}",
            "ab + two  words$and morein italics",
        ),
        (r"\mathrm{a b}\mathit{c}\mathsf{d}\mathtt{e}", "abcde"),
        (r"\mathbf{x} \in \mathbb{R}^n", "x ∈ ℝⁿ"),
        (
            r"\mathbb{N}\mathbb{Z}\mathbb{Q}\mathbb{R}\mathbb{C}\mathbb{P}\mathbb{H}",
            "ℕℤℚℝℂℙℍ",
        ),
        (r"\{\}\%\$\&\#\_", "{}%$&#_"),
    ]);
    let box_ = draw(r"\mathbf{x}\boldsymbol{\alpha}\bm{y}\textbf{two  words}z").unwrap();
    let (last, bold) = box_.rows[0].split_last().unwrap();
    assert_eq!(*last, ('z', Style::new()));
    assert!(bold.iter().all(|&(_, style)| style == BOLD));
}

#[test]
fn scripts_are_sub_then_super_unicode_only_if_every_character_fits() {
    draws(&[
        (
            r"x^2,x^n,A^T,A^{-1},2^{n-1},e^{-rT}",
            "x², xⁿ, Aᵀ, A⁻¹, 2ⁿ⁻¹, e⁻ʳᵀ",
        ),
        (
            r"x^*,x^\prime,x^\dagger,x^\top,x^\circ",
            "x*, x′, x†, xᵀ, x°",
        ),
        (r"e^{i\pi} + 1 = 0", "e^(iπ) + 1 = 0"),
        (r"\mathbb{R}^{m\times n}", "ℝ^(m×n)"),
        (r"x_1,a_{ij},x_{k+1},\sum^n_{i=1}", "x₁, aᵢⱼ, xₖ₊₁, ∑ᵢ₌₁ⁿ"),
        (
            r"\sigma_b,S_T,x_{max},a_{i,j},x^{k+1}",
            "σ_b, S_T, x_(max), a_(i,j), xᵏ⁺¹",
        ),
        (r"x^{a\leq b}", "x^(a≤b)"),
        (r"\hat{\beta} = (X^T X)^{-1} X^T y", "β\u{302} = (XᵀX)⁻¹Xᵀy"),
        (r"{ab}^2,{x^2}^3", "(ab)², (x²)³"),
    ]);
}

#[test]
fn a_plain_subscript_does_not_steal_a_unicode_superscript() {
    draws(&[
        (r"a_b^c", "aᶜ_b"),
        (r"\sigma^2_b", "σ²_b"),
        (r"a_b^Q", "a_b^Q"),
        (r"a_1^c", "a₁ᶜ"),
    ]);
}

#[test]
fn a_script_needs_a_visible_base() {
    for source in [r"{}^2x", r"{{}}_1+x^2", r"{\quad}^2", r"\text{ }^2"] {
        assert!(draw(source).is_none(), "{source}");
    }
    draws(&[(r"(x)^2", "(x)²"), (r"{}x^2", "x²")]);
}

#[test]
fn radicals_group_an_exposed_superscript_but_not_a_subscript() {
    draws(&[
        (r"\sqrt{x^2}", "√(x²)"),
        (r"\sqrt{x_1}", "√x₁"),
        (r"\sqrt{x}^2", "(√x)²"),
        (r"\sqrt{(x^2)}", "√(x²)"),
        (r"\sqrt{{x^2}}", "√(x²)"),
        (r"\sqrt{\partial x^2}", "√(∂x²)"),
        (r"\sqrt{x_{i^2}}", "√x_(i²)"),
    ]);
}

#[test]
fn roots_group_more_than_an_atom() {
    draws(&[
        (r"\sqrt{123}\sqrt[3]{x'}\sqrt[4]{(a+b)}", "√123∛x'∜(a+b)"),
        (
            r"\sqrt{k^2+1}\sqrt{\partial V}\sqrt{\sqrt{x}}",
            "√(k²+1)√∂V√√x",
        ),
        (r"\sqrt{ab}\sqrt{x}^2\sqrt{1.25}", "√(ab)(√x)²√1.25"),
        (r"\sqrt{2}3 + \sqrt{x}!", "(√2)3 + (√x)!"),
        (r"\sqrt{a,b} + \sqrt{1,000}", "√(a, b) + √1,000"),
    ]);
}

#[test]
fn fractions_protect_their_operands_and_neighbours() {
    draws(&[
        (r"\frac{a}{b}c", "(a/b)c"),
        (r"x/\frac{a}{b}", "x/(a/b)"),
        (r"2 \cdot \frac{a}{b}", "2 · (a/b)"),
        (r"\frac{x+1}{y}", "(x+1)/y"),
        (r"\frac{1}{2x}", "1/(2x)"),
        (r"\frac{1}{1,000}", "1/1,000"),
        (r"\frac{2x}{(y+1)}", "2x/(y+1)"),
        (r"\frac{a/b}{x}", "(a/b)/x"),
        (r"\frac{1}{\frac{a}{b}}", "1/(a/b)"),
        (r"\frac{\frac{a}{b}}{c}", "(a/b)/c"),
        (r"x^{\frac{1}{2}}", "x^(1/2)"),
        (r"\frac{a}{b}^2", "(a/b)²"),
        (
            r"f(\dfrac{a}{b},\tfrac{c}{d})-\frac{\partial V}{\partial S} = N(d_1)",
            "f(a/b, c/d) - ∂V/∂S = N(d₁)",
        ),
        (r"\frac{d^2y}{dx^2}=\frac{dy}{dx}", "d²y/dx² = dy/dx"),
        (r"\frac{ab}{dx}", "ab/(dx)"),
        (r"\frac{d+1}{dx}", "(d+1)/(dx)"),
        (r"\mathbf{\frac{a}{b}}c", "(a/b)c"),
        (r"\frac{a}{b}\,c", "a/b c"),
        (r"\binom{n}{k}", "(n choose k)"),
    ]);
}

#[test]
fn accents_have_one_base_and_take_no_more_columns() {
    draws(&[(
        r"\hat x\bar x\overline x\tilde x\vec x\dot x\ddot x",
        "x\u{302}x\u{304}x\u{304}x\u{303}x\u{20d7}x\u{307}x\u{308}",
    )]);
}

#[test]
fn the_complete_capital_alphabets_use_one_column_per_letter() {
    let letters = 'A'..='Z';
    for (command, expected) in [
        ("mathbb", "𝔸𝔹ℂ𝔻𝔼𝔽𝔾ℍ𝕀𝕁𝕂𝕃𝕄ℕ𝕆ℙℚℝ𝕊𝕋𝕌𝕍𝕎𝕏𝕐ℤ"),
        ("mathcal", "𝒜ℬ𝒞𝒟ℰℱ𝒢ℋℐ𝒥𝒦ℒℳ𝒩𝒪𝒫𝒬ℛ𝒮𝒯𝒰𝒱𝒲𝒳𝒴𝒵"),
    ] {
        let source: String = letters
            .clone()
            .map(|c| format!(r"\{command}{{{c}}}"))
            .collect();
        draws(&[(&source, expected)]);
        for c in expected.chars() {
            assert_eq!(width(c.encode_utf8(&mut [0; 4])), 1, "{c}");
        }
    }
    draws(&[(r"\mathcal{N}(0, 1),\mathcal{L}", "𝒩(0,1), ℒ")]);
}

#[test]
fn extra_math_spacing_follows_the_modulus_and_scripted_operator_classes() {
    draws(&[
        (r"a^{p-1} \equiv 1 \pmod{p}", "aᵖ⁻¹ ≡ 1 (mod p)"),
        (r"a\bmod p", "a mod p"),
        (r"x_{a\bmod p}", "x_(a mod p)"),
        (
            r"\lim_{n\to\infty}(1+x/n)^n = e^x",
            "lim_(n→∞) (1 + x/n)ⁿ = eˣ",
        ),
        (r"\sum_{k=1}^n(a_k+b_k)", "∑ₖ₌₁ⁿ (aₖ + bₖ)"),
        (r"\sin(x),\det(A)", "sin(x), det(A)"),
    ]);
}

#[test]
fn matrix_cells_align_right_and_a_trailing_row_separator_does_not_add_a_row() {
    matrix_draws(&[
        (
            r"\begin{bmatrix}1&12&123\\100&-2&0\\x_1&\hat{\beta}&-10\\\end{bmatrix}",
            &[
                "┌   1  12  123 ┐",
                "│ 100  -2    0 │",
                "└  x₁   β\u{302}  -10 ┘",
            ],
        ),
        (r"\begin{pmatrix}a&b\end{pmatrix}", &["( a  b )"]),
        (r"\begin{bmatrix}a&b\end{bmatrix}", &["[ a  b ]"]),
        (r"\begin{vmatrix}a&b\end{vmatrix}", &["| a  b |"]),
        (r"\begin{Vmatrix}a&b\end{Vmatrix}", &["‖ a  b ‖"]),
    ]);
}

#[test]
fn a_nested_script_keeps_the_outer_script_in_plain_form() {
    draws(&[
        (r"e^{-x^2}", "e^(-x²)"),
        (r"\int_{-\infty}^{\infty}", "∫_(-∞)^∞"),
        (r"x^{y_1}", "x^(y₁)"),
    ]);
}

#[test]
fn ragged_matrices_pad_empty_cells_and_scripts_use_the_top_and_bottom() {
    matrix_draws(&[
        (
            r"\begin{pmatrix} 14 & 2 \\ 0 \end{pmatrix}_1^T",
            &["╭ 14  2 ╮ᵀ", "╰  0    ╯₁"],
        ),
        (
            r"\begin{vmatrix}x & 2 \\ 3 & -4 \end{vmatrix}",
            &["│ x   2 │", "│ 3  -4 │"],
        ),
        (
            r"\begin{Vmatrix}1 \\ -1\end{Vmatrix}",
            &["║  1 ║", "║ -1 ║"],
        ),
        (
            r"v=\begin{matrix}1&2\\3&4\\5&6\end{matrix}",
            &["    1  2", "v = 3  4", "    5  6"],
        ),
        (r"\begin{bmatrix}a\end{bmatrix}^{-1}", &["[ a ]⁻¹"]),
        (r"\begin{bmatrix}a\end{bmatrix}_b^2", &["[ a ]²_b"]),
    ]);
}

#[test]
fn an_unsupported_matrix_cell_or_mismatched_environment_rejects_the_whole_formula() {
    for source in [
        r"\begin{pmatrix}1&2\\3&4\end{bmatrix}",
        r"\begin{pmatrix}a&\unknown\end{pmatrix}",
        r"\begin{pmatrix}x\\[2pt]y\end{pmatrix}",
    ] {
        assert!(draw_display(source, 80).is_none(), "{source}");
    }
}

#[test]
fn a_matrix_has_a_one_row_form_in_nested_or_inline_maths() {
    draws(&[
        (
            r"S=\begin{bmatrix}2&0\\0&-1\end{bmatrix}",
            "S = [2 0; 0 -1]",
        ),
        (r"\begin{pmatrix}1&1\\1&0\end{pmatrix}^{n}", "(1 1; 1 0)ⁿ"),
        (r"\begin{vmatrix}a&b\\c&d\end{vmatrix}", "|a b; c d|"),
        (
            r"\begin{bmatrix}a+b&c\\d&e\end{bmatrix}",
            "[a + b, c; d, e]",
        ),
        (
            r"\det\bigl(\begin{smallmatrix}a&b\\c&d\end{smallmatrix}\bigr)=ad-bc",
            "det(a b; c d) = ad - bc",
        ),
        (r"\begin{matrix}a&b\\c&d\end{matrix}", "a b; c d"),
        (
            r"A=\begin{matrix}a&b\\c&d\end{matrix}+B",
            "A = (a b; c d) + B",
        ),
        (
            r"\begin{bmatrix}a,b & c \\ d & e;f\end{bmatrix}",
            "[(a, b), c; d, (e; f)]",
        ),
        (r"\begin{bmatrix}a&&c\\d&e\end{bmatrix}", "[a, , c; d, e]"),
        (r"\sqrt{\begin{bmatrix}a\\b\end{bmatrix}}", "√[a; b]"),
        (r"x^{\begin{bmatrix}1\\2\end{bmatrix}}", "x^([1; 2])"),
        (r"\frac{1}{\begin{bmatrix}1\\2\end{bmatrix}}", "1/[1; 2]"),
    ]);
    matrix_draws(&[(
        r"\begin{pmatrix}\begin{bmatrix}1\\2\end{bmatrix}\\0\end{pmatrix}",
        &["╭ [1; 2] ╮", "╰      0 ╯"],
    )]);
}

#[test]
fn quadratic_padding_uses_the_one_row_form() {
    let tall = format!(r"\begin{{bmatrix}}{}1\end{{bmatrix}}", r"1\\".repeat(64));
    let wide = format!(r"\begin{{bmatrix}}{}1\end{{bmatrix}}", "1&".repeat(64));
    assert!(draw_display(&tall, 512).is_some());
    assert!(draw_display(&wide, 512).is_some());
    let joined = tall + &wide;
    assert_eq!(draw_display(&joined, 512).unwrap().rows.len(), 1);
}

#[test]
fn an_alignment_cell_uses_the_operand_to_its_left() {
    matrix_draws(&[
        (
            r"\begin{align} a&+ b &c&=d\\ z&- 1 & xyz&=2 \end{align}",
            &["a + b     c = d", "z - 1   xyz = 2"],
        ),
        (
            r"\begin{equation*}\begin{aligned} x &= 1 \\ &= 2 \end{aligned}\end{equation*}",
            &["x = 1", "  = 2"],
        ),
    ]);
}

#[test]
fn only_a_whole_outer_equation_can_be_unwrapped() {
    matrix_draws(&[(
        r"\begin{equation} f(x) = x^2 \end{equation}",
        &["f(x) = x²"],
    )]);
    for source in [
        r"x^2 + \begin{equation} y \end{equation}",
        r"\begin{equation}x\end{equation*}",
        r"\begin{equation*}x\end{equation*}^2",
        r"\begin{gather} x \\ y \end{gather}",
    ] {
        assert!(draw_display(source, 80).is_none(), "{source}");
    }
    assert!(draw(r"\begin{equation}x\end{equation}").is_none());
}

fn matrix_draws(cases: &[(&str, &[&str])]) {
    for &(source, expected) in cases {
        let result = draw_display(source, 80).unwrap_or_else(|| panic!("did not draw {source}"));
        let rows: Vec<String> = result
            .rows
            .iter()
            .map(|r| r.iter().map(|(c, _)| c).collect())
            .collect();
        assert_eq!(rows, expected, "{source}");
        assert_eq!(result.middle, (expected.len() - 1) / 2);
        assert!(
            rows.iter().all(|row| width(row) == result.width),
            "{source}"
        );
    }
}

#[test]
fn anything_unknown_or_incomplete_falls_back_as_a_whole() {
    for source in [
        r"\underbrace{a+b}_{n} + x^2",
        r"\frac{1}{",
        r"a}{b",
        r"\sqrt[5]{x}",
        r"\hat{xy}",
        r"\mathbb{b}",
        r"\mathcal{1}",
        r"\begin{array}x\end{array}",
        r"x\\y",
        r"x&y",
        r"x^",
        r"x^2^3",
        r"x_{\unknown}",
        r"x + \text{\unknown}",
    ] {
        assert!(draw(source).is_none(), "{source}");
    }
    let deep = format!("{}x{}", "{".repeat(33), "}".repeat(33));
    assert!(draw(&deep).is_none());
}
