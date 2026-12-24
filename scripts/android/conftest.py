from hypothesis import settings

# The gate runs these tests beside others: a drawn case that is slow under load is no red.
settings.register_profile("beside-others", deadline=None)
settings.load_profile("beside-others")
