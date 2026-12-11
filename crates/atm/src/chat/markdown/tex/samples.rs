//! Examples from two tutors, including a bare aligned block, through terminal Markdown.

fn check(source: &str, expected: &[&str]) {
    let drawn: Vec<String> = super::super::rows(source, 200)
        .0
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|span| span.content.into_owned())
                .collect()
        })
        .collect();
    let lines: Vec<_> = drawn.iter().map(|line| line.trim_end()).collect();
    assert_eq!(lines, expected, "{source}");
    eprintln!(
        "{} → {}",
        source.split_whitespace().collect::<Vec<_>>().join(" "),
        lines.join(" ⏎ ")
    );
}

macro_rules! sample {
    ($name:ident, $source:literal, [$($row:literal),+ $(,)?]) => {
        #[test]
        fn $name() {
            check($source, &[$($row),+]);
        }
    };
}

sample!(
    s01_positive_quadratic,
    r"$x^\top S x > 0$ for all $x \neq 0$",
    ["xᵀSx > 0 for all x ≠ 0"]
);
sample!(s02_saddle, r"$f(x,y) = 2x^2 - y^2$", ["f(x, y) = 2x² - y²"]);
sample!(
    s03_determinant,
    r"$\det S = \lambda_1 \lambda_2$",
    ["det S = λ₁λ₂"]
);
sample!(
    s04_indefinite_matrix,
    r"$$S = \begin{bmatrix} 2 & 0 \\ 0 & -1 \end{bmatrix}$$",
    ["S = ┌ 2   0 ┐", "    └ 0  -1 ┘",]
);
sample!(
    s05_svd,
    r"$$A = U \Sigma V^\top = \sigma_1 u_1 v_1^\top + \sigma_2 u_2 v_2^\top + \cdots + \sigma_r u_r v_r^\top$$",
    ["A = UΣVᵀ = σ₁u₁v₁ᵀ + σ₂u₂v₂ᵀ + ⋯ + σᵣuᵣvᵣᵀ",]
);
sample!(
    s06_quadratic_working,
    r"$$\begin{aligned}
x^\top S x &= (c_1 q_1 + c_2 q_2)^\top S (c_1 q_1 + c_2 q_2) \\
           &= \lambda_1 c_1^2 + \lambda_2 c_2^2
\end{aligned}$$",
    [
        "xᵀSx = (c₁q₁ + c₂q₂)ᵀS(c₁q₁ + c₂q₂)",
        "     = λ₁c₁² + λ₂c₂²",
    ]
);
sample!(
    s07_matrix_cases,
    r"$$S \text{ is } \begin{cases} \text{positive definite} & \text{if all } \lambda_i > 0 \\ \text{indefinite} & \text{if some } \lambda_i > 0 \text{ and some } \lambda_j < 0 \end{cases}$$",
    [
        "S is ╭ positive definite  if all λᵢ > 0",
        "     ╰ indefinite         if some λᵢ > 0 and some λⱼ < 0",
    ]
);
sample!(
    s08_svd_norm,
    r"$$\|A - A_k\|_2 = \sigma_{k+1}$$",
    ["‖A - Aₖ‖₂ = σₖ₊₁"]
);
sample!(
    s09_sum_of_cubes,
    r"$\sum_{k=1}^{n} k^3 = \left(\frac{n(n+1)}{2}\right)^2$",
    ["∑ₖ₌₁ⁿ k³ = (n(n+1)/2)²"]
);
sample!(
    s10_choose,
    r"$\binom{2n}{n} \sim \frac{4^n}{\sqrt{\pi n}}$",
    ["(2n choose n) ∼ 4ⁿ/√(πn)"]
);
sample!(
    s11_fermat,
    r"$a^{p-1} \equiv 1 \pmod{p}$",
    ["aᵖ⁻¹ ≡ 1 (mod p)"]
);
sample!(
    s12_markov,
    r"$\mathbb{P}(X \ge a) \le \frac{\mathbb{E}[X]}{a}$",
    ["ℙ(X ≥ a) ≤ 𝔼[X]/a"]
);
sample!(
    s13_smallmatrix,
    r"$\det\bigl(\begin{smallmatrix} a & b \\ c & d \end{smallmatrix}\bigr) = ad - bc$",
    ["det(a b; c d) = ad - bc"]
);
sample!(
    s14_gaussian_integral,
    r"\[ \int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi} \]",
    ["∫_(-∞)^∞ e^(-x²) dx = √π"]
);
sample!(
    s15_exponential,
    r"$$\lim_{n\to\infty}\left(1+\frac{x}{n}\right)^{n} = e^{x}$$",
    ["lim_(n→∞) (1 + x/n)ⁿ = eˣ"]
);
sample!(
    s16_fibonacci,
    r"\[
\begin{pmatrix} 1 & 1 \\ 1 & 0 \end{pmatrix}^{n}
= \begin{pmatrix} F_{n+1} & F_n \\ F_n & F_{n-1} \end{pmatrix}
\]",
    ["╭ 1  1 ╮ⁿ = ╭ Fₙ₊₁    Fₙ ╮", "╰ 1  0 ╯    ╰   Fₙ  Fₙ₋₁ ╯",]
);
sample!(
    s17_vandermonde,
    r"\[
\begin{vmatrix} 1 & a & a^2 \\ 1 & b & b^2 \\ 1 & c & c^2 \end{vmatrix} = (b-a)(c-a)(c-b)
\]",
    [
        "│ 1  a  a² │",
        "│ 1  b  b² │ = (b - a)(c - a)(c - b)",
        "│ 1  c  c² │",
    ]
);
sample!(
    s18_telescoping,
    r"\begin{align*}
\sum_{k=1}^{n} \frac{1}{k(k+1)} &= \sum_{k=1}^{n} \left( \frac{1}{k} - \frac{1}{k+1} \right) \\
&= 1 - \frac{1}{n+1} \\
&= \frac{n}{n+1}
\end{align*}",
    [
        "∑ₖ₌₁ⁿ 1/(k(k+1)) = ∑ₖ₌₁ⁿ (1/k - 1/(k+1))",
        "                 = 1 - 1/(n+1)",
        "                 = n/(n+1)",
    ]
);
sample!(
    s19_derangements,
    r"\[
D_n =
\begin{cases}
1 & \text{if } n = 0, \\
0 & \text{if } n = 1, \\
(n-1)\,(D_{n-1} + D_{n-2}) & \text{if } n \ge 2.
\end{cases}
\]",
    [
        "     ╭ 1                      if n = 0,",
        "Dₙ = ┤ 0                      if n = 1,",
        "     ╰ (n - 1) (Dₙ₋₁ + Dₙ₋₂)  if n ≥ 2.",
    ]
);
