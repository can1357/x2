def f():
    import alpha.beta
    import gamma.delta as alias
    from package import member as local
    return alpha, alias, local
